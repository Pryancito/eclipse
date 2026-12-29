//! Minimal procfs implementation for Linux userland compatibility.

use alloc::{fmt::Write as _, string::String, sync::Arc, vec::Vec};
use core::any::Any;
use core::time::Duration;
use lazy_static::lazy_static;

use kernel_hal::drivers;
use rcore_fs::vfs::{
    FileSystem, FileType, FsError, FsInfo, INode, Metadata, PollStatus, Result, Timespec, Walked,
};
use zircon_object::object::KernelObject;
#[cfg(test)]
use zircon_object::task::Job;
use zircon_object::task::{Process, Status, Thread, ThreadState, ROOT_JOB};

use super::proc_self::{Held, ProcessLink};
use crate::process::ProcessExt;

/// `/proc/<pid>/cmdline` and `environ` out of the process's memory.
mod arg_area;
#[cfg(test)]
mod comm_field_tests;
#[cfg(test)]
mod comm_tests;
/// `/proc/cpuinfo`, in its own file for the size ratchet.
mod cpuinfo;
#[cfg(test)]
mod cwd_tests;
#[cfg(test)]
mod root_listing_tests;
use cpuinfo::proc_cpuinfo_content;
/// `/proc/diskstats`: what each disk has read and written.
mod diskstats;
#[cfg(test)]
mod exited_leader_tests;
#[cfg(test)]
mod faults_tests;
/// `/proc/hunter_feed`: verified signature feeds.
mod hunter_feed_proc;
/// `/proc/hunter_net`: hunter's network monitor.
mod hunter_net;
/// `/proc/hunter`, read and written: hunter's report and its control plane.
mod hunter_proc;
#[cfg(test)]
mod hunter_proc_tests;
mod id_map;
/// `/proc/interrupts`: each interrupt's count on each CPU.
mod interrupts;
mod io;
/// `/proc/<pid>/kmem` and `kmem_limit`: its kernel memory quota.
mod kmem;
/// The addresses of `/proc/<pid>/stat` and the `[heap]` and `[stack]` of
/// `maps`, in their own file for the size ratchet.
mod layout;
/// `/proc/<pid>/limits`, in its own file for the same reason.
mod limits;
#[cfg(test)]
mod mounts_tests;
#[cfg(test)]
mod net_arp_tests;
mod ns;
mod pid_ns_root;
mod tid_top;
pub use pid_ns_root::ProcNsFS;
/// `/proc/<pid>/oom_score_adj`, `oom_adj` and `oom_score`.
mod ipc_sysctl;
mod locks;
mod mqueue_sysctl;
mod oom;
pub(crate) mod owner;
#[cfg(test)]
mod owner_tests;
#[cfg(test)]
mod pid_stat_tests;
#[cfg(test)]
mod pid_tree_tests;
/// `/proc/present`, in its own file: `procfs.rs` sits on the size ratchet.
mod present;
#[cfg(test)]
mod seq_tests;
#[cfg(test)]
mod stat_tests;
/// `/proc/<pid>/status`, in its own file for the same reason.
mod status;
#[cfg(test)]
mod sys_tests;

mod fixed_files;
use fixed_files::*;
#[cfg(test)]
mod zombie_tests;
use hunter_feed_proc::ProcHunterFeedINode;
use hunter_net::ProcHunterNetINode;
use hunter_proc::{ProcHunterBootINode, ProcHunterINode, ProcHunterScanINode};
use present::proc_present_content;
use status::{proc_pid_status, proc_task_status};
use zcore_drivers::wire::{IpAddress, IpCidr};

const PROC_ROOT_STATIC: [&str; 67] = [
    "net",
    "devices",
    "hung",
    "gpuready",
    "gpulink",
    "present",
    "oops",
    "memhogs",
    "kheap",
    "sysvipc",
    "meminfo",
    "syscalls",
    "cmdline",
    "cpuinfo",
    "swaps",
    "uptime",
    "mounts",
    "self",
    "thread-self",
    "stat",
    "loadavg",
    "locks",
    "diskstats",
    "interrupts",
    "sys",
    "version",
    "perf",
    "hunter",
    "hunter_scan",
    "hunter_net",
    "hunter_feed",
    "hunter_firewall",
    "hunter_boot",
    "filesystems",
    "gpudbg",
    "stalls",
    "gpustep5",
    "gpustep6",
    "gpustep7",
    "gpustep8",
    "gpustep9",
    "gpustep10",
    "gpustep14",
    "gpustep15",
    "gpustep16",
    "gpustep17",
    "gpustep18",
    "gpustep19",
    "gpustep20",
    "gpustep21",
    "gpustep22",
    "gpustep23",
    "gpudump",
    "gpuinit",
    "gpubench",
    "gpuedid",
    "gpusnd",
    "gpusurvive",
    "gpucefill",
    "gpucefillp2p",
    "gpuroles",
    "usbhid",
    "bootprofile",
    "kbd",
    "udrivers",
    "udevices",
    "switch_root",
];

/// A number as `/proc` takes one in a name (`name_to_int`): decimal digits
/// only, and no leading zero. `/proc/05` and `/proc/self/fd/05` are no
/// entries on Linux (gVisor `InvalidTaskNames`, `NoncanonicalNames`), and
/// neither is `+5`, which `str::parse` takes.
pub(crate) fn proc_name_to_int(name: &str) -> Option<u64> {
    let bytes = name.as_bytes();
    if bytes.is_empty()
        || !bytes.iter().all(u8::is_ascii_digit)
        || (bytes[0] == b'0' && bytes.len() > 1)
    {
        return None;
    }
    name.parse().ok()
}

/// The machine's live processes. The census itself is
/// `process::live_processes` (`for_each_process`), which the OOM killer walks
/// too: two walks of the job tree would drift, and the one that drifted would
/// be whichever had no reader watching it.
fn all_processes() -> Vec<Arc<Process>> {
    crate::process::live_processes()
}

/// The processes `/proc` has a directory for: the live ones and the zombies
/// nobody has reaped, which `ps` shows as `<defunct>` and which had none.
fn pid_dir_processes() -> Vec<Arc<Process>> {
    let mut procs = all_processes();
    procs.extend(crate::process::unreaped_zombies());
    procs
}

fn current_process_id() -> Option<u64> {
    let arc = kernel_hal::thread::get_current_thread()?;
    let thread = arc.downcast::<Thread>().ok()?;
    Some(thread.proc().id() as u64)
}

fn current_process() -> Option<Arc<Process>> {
    let arc = kernel_hal::thread::get_current_thread()?;
    let thread = arc.downcast::<Thread>().ok()?;
    Some(thread.proc().clone())
}

/// Whether the process making this call may read what `target` is doing.
///
/// `ptrace_may_access(task, PTRACE_MODE_READ_FSCREDS)`, which in Linux guards
/// `/proc/<pid>/environ`, `maps`, `fd/` and `exe` -- everything that says what
/// another process is holding rather than merely that it exists. None of them
/// asked anything here: every process could read every other process's
/// environment (where programs are still handed passwords and tokens), its
/// address map (which is what ASLR exists to hide) and the name of every file
/// it has open.
///
/// `stat`, `status`, `statm`, `cmdline` and `comm` stay open to everybody,
/// because `ps` reads them and Linux leaves them world-readable.
///
/// With no current thread there is no caller to judge: that is the kernel
/// reading its own procfs, never userspace, so it goes through. Refusing
/// instead would make a kernel-side read of `/proc/self/exe` fail.
pub(super) fn may_read_innards_of(target: &Process) -> bool {
    may_read_innards_between(current_process().as_ref(), target)
}

/// [`may_read_innards_of`] as an answer: `EACCES` when the caller may not.
///
/// Asked again on every use of an fd/fdinfo directory or a cwd/root/exe
/// link, and not only when it is opened (`proc_fd_access_allowed`): a
/// descriptor of `/proc/<pid>/fd` taken while the target was the caller's
/// own kept listing and reopening its files after it exec'd a setuid
/// program.
pub(super) fn check_innards_of(target: &Process) -> Result<()> {
    if may_read_innards_of(target) {
        Ok(())
    } else {
        Err(FsError::NoPermission)
    }
}

/// [`may_read_innards_of`] with the caller as an argument.
///
/// The caller comes from `kernel_hal::thread::get_current_thread()`, which
/// answers `None` in every host test: with it read inside, the only reachable
/// answer is the first `return true` and the two rules below it -- a process
/// reading its own `/proc/<pid>/maps`, and the credential comparison -- are
/// not decidable from a test at all.
fn may_read_innards_between(caller: Option<&Arc<Process>>, target: &Process) -> bool {
    let Some(caller) = caller else {
        return true;
    };
    if caller.id() == target.id() {
        return true;
    }
    let (Some(caller_linux), Some(target_linux)) = (caller.try_linux(), target.try_linux()) else {
        // One of the two is past teardown and has no credentials left to
        // compare. `effective_pgid` tolerates the same race.
        return true;
    };
    crate::process::LinuxProcess::may_read_process_innards(
        &caller_linux.credentials(),
        &target_linux.credentials(),
        false,
        target_linux.dumpable(),
    )
}

/// A name as `/proc` carries it once it is a name: cut to what Linux stores,
/// at the first NUL, and without the parentheses that frame field 2 of
/// `/proc/<pid>/stat`.
///
/// The cut is `TASK_COMM_LEN - 1` **BYTES**, on a character boundary; it used
/// to be fifteen CHARACTERS. `set_task_comm` copies fifteen bytes and every
/// reader sizes its column for that many -- `ps -o comm`, `top`'s COMMAND, and
/// the sixteen-wide NAME column of `/proc/perf/tasks` right here. Fifteen
/// characters of a name that is not ASCII are up to sixty bytes (a name of
/// fifteen `ñ` measured thirty), so a Spanish basename came out twice as wide
/// as the column it was aligned against. Stopping at the character before
/// the limit rather than at the byte keeps the string valid UTF-8, which is
/// the one thing Linux does not have to care about.
///
/// A NUL ends the name, as it does in Linux: `strncpy_from_user` stops there
/// and `__set_task_comm` copies a C string. It used to become `_`, so a name
/// Linux stores as "na" read back as "na_me".
///
/// The parentheses are this kernel's own deviation, kept on purpose: `(` and
/// `)` become `_` so the `threads` listing, which puts the name between
/// them, needs no rule for finding its end. Linux prints them as they are
/// and its readers split at the last `)`.
///
/// No basename cut here: that is what exec does to a PATH, and
/// [`exec_comm`] does it. A name set with `prctl(PR_SET_NAME)` or written to
/// `/proc/*/comm` is stored by `__set_task_comm` as given, so "IPC I/O
/// Child" -- a Firefox thread -- reads back whole, as `PR_GET_NAME` gives it.
fn set_comm(name: &str) -> String {
    const MAX_BYTES: usize = crate::thread::TASK_COMM_LEN - 1;
    let name = name.split('\0').next().unwrap_or(name);
    let mut s = String::new();
    for c in name.chars() {
        let ch = match c {
            '(' | ')' => '_',
            _ => c,
        };
        if s.len() + ch.len_utf8() > MAX_BYTES {
            break;
        }
        s.push(ch);
    }
    s
}

/// The name a task takes from the file it executes: `begin_new_exec` calls
/// `__set_task_comm(me, kbasename(bprm->filename))`, so only the part after
/// the last `/`, then the same cut as [`set_comm`]. A path with no basename
/// left (`""`, `"/usr/bin/"`) answers "process" rather than nothing, so a
/// listing always has a name to show.
fn exec_comm(path: &str) -> String {
    let base = path.rsplit('/').next().unwrap_or(path);
    let s = set_comm(base);
    if s.is_empty() {
        String::from("process")
    } else {
        s
    }
}

/// A name as the ONE-LINE files have to carry it: `\n` escaped so the line
/// stays one line, and `\` escaped so that escape can be undone.
///
/// Linux escapes these same two characters in `status` (`proc_task_name`
/// calls `seq_escape_str` with `ESCAPE_SPACE | ESCAPE_SPECIAL` limited to
/// `"\n\\"`), and nothing in `stat` or `comm`, which take the name as it
/// is. The listings of this kernel's own (`threads`, the top table) escape
/// it too, being positional lines.
fn escaped_comm(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out
}

/// The letter `ps` expects for a thread's scheduling state.
///
/// Written out twice before -- once here for `/proc/<pid>/stat` and once
/// inside `proc_pid_threads` -- for two files that describe the same threads
/// and so must not disagree about them. Every blocked flavour ends in
/// [`ThreadState::Blocked`] (`BlockedFutex` is `0x303`), which is what the
/// mask reads, and none of them is Linux's uninterruptible `D`: nothing in
/// this kernel waits that way.
fn thread_state_char(state: ThreadState) -> char {
    match state {
        // Suspended by `zx_task_suspend` -- Linux's "stopped by a signal".
        ThreadState::Suspended => 'T',
        ThreadState::Dying | ThreadState::Dead => 'Z',
        s if (s as u32) & 0xff == ThreadState::Blocked as u32 => 'S',
        _ => 'R',
    }
}

/// [`thread_state_char`] for a thread of `proc`, which a job-control stop
/// makes `T` (`TASK_STOPPED`) while it is not on its way out. A stopped
/// thread is parked in the run loop, not in a syscall, so it read as `R`,
/// and `ps` showed a Ctrl-Z'd job as running.
fn task_state_char(proc: &Process, state: ThreadState) -> char {
    match thread_state_char(state) {
        'Z' => 'Z',
        _ if proc.try_linux().is_some_and(|lp| lp.is_job_stopped()) => 'T',
        letter => letter,
    }
}

/// The state letter for `/proc/<pid>/stat` and `/proc/<pid>/status`.
///
/// Linux reports the thread-group leader's scheduling state, and the
/// distinction that matters is running versus asleep. The process-level
/// [`Status`] cannot express it — it is `Running` for every live process — so
/// this asks the leader thread, which the run loop now marks blocked whenever
/// its syscall future parks.
fn proc_state_char(proc: &Process) -> char {
    if let Status::Exited(_) = proc.status() {
        return 'Z';
    }
    match proc_first_thread(proc).map(|t| t.state()) {
        Some(state) => task_state_char(proc, state),
        // No leader thread yet: created, not started.
        None => 'S',
    }
}

/// `/proc/<pid>/threads`: one line per thread — tid, state, name, and the
/// syscall it is in.
///
/// Linux answers this with `/proc/<pid>/task/<tid>/{comm,status,syscall}`, a
/// directory per thread; this is the same information in one read, which is
/// what a hang needs. A process asleep as a whole says nothing about WHY: a
/// browser parked in `epoll_wait` on its IPC thread and one stuck in a futex
/// held by a dead peer look identical from `/proc/<pid>/status`. Per thread,
/// with the name userspace gave it through `prctl(PR_SET_NAME)`, they do not.
///
/// Syscall numbers are the raw x86_64 ones (`asm/unistd_64.h`); `-` means the
/// thread is in user code.
fn proc_pid_threads(proc: &Process) -> String {
    use crate::thread::ThreadExt;
    use core::fmt::Write;
    let mut out = String::from("# tid state (name) syscall\n");
    for thread in proc.threads() {
        let tid = thread.id();
        let state = task_state_char(proc, thread.state());
        // try_lock: a thread tearing down may hold its own lock, and a /proc
        // read must never block on it.
        let name = thread
            .try_lock_linux()
            .map(|lt| lt.comm.clone())
            .filter(|c| !c.is_empty())
            .map(|c| set_comm(&c))
            .unwrap_or_else(|| String::from("-"));
        // The name goes in parentheses, like field 2 of `/proc/<pid>/stat`,
        // because this line is positional and a name may hold spaces: Firefox
        // calls its threads "Web Content" and "IPC I/O Child", and an
        // unquoted name shifted the syscall one column per space -- on the one
        // file whose whole job is to say which syscall a thread is stuck in.
        // `set_comm` has already turned any parenthesis in the name into
        // `_`, so the closing one is unambiguous and the same "split after the
        // last `)`" a reader already does for `stat` works here.
        let name = escaped_comm(&name);
        match thread.current_syscall() {
            Some(num) => {
                let _ = writeln!(out, "{} {} ({}) {}", tid, state, name, num);
            }
            None => {
                let _ = writeln!(out, "{} {} ({}) -", tid, state, name);
            }
        }
    }
    out
}

fn proc_comm(proc: &Process) -> String {
    // A name set through `prctl(PR_SET_NAME)` on the leader thread wins — that
    // is what Linux reports in `/proc/<pid>/comm` — and threads that never set
    // one fall back to the executable's basename below.
    if let Some(thread) = proc_first_thread(proc) {
        use crate::thread::ThreadExt;
        if let Some(lt) = thread.try_lock_linux() {
            if !lt.comm.is_empty() {
                let comm = lt.comm.clone();
                drop(lt);
                return set_comm(&comm);
            }
        }
    }
    // try_linux: /proc readers run on processes looked up by pid, which may be
    // tearing down concurrently. `exe_basename_comm` falls back to the kobject
    // name on a miss rather than panicking the reader.
    exe_basename_comm(proc)
}

fn proc_ppid(proc: &Process) -> u64 {
    proc.try_linux()
        .and_then(|lp| lp.parent())
        .map(|p| p.id())
        .unwrap_or(0)
}

/// The first (leader) thread of a process, if any, for reporting its
/// scheduling attributes: a leader that has exited before the rest of its
/// group is still that, a zombie (see `process::exited_leader`).
fn proc_first_thread(proc: &Process) -> Option<Arc<Thread>> {
    crate::process::exited_leader_of(proc).or_else(|| proc.threads().first().cloned())
}

fn proc_pid_stat(proc: &Process) -> String {
    proc_task_stat(proc, None)
}

/// The name a thread reports when it never named itself: the executable's
/// basename, which is where a task's `comm` starts in Linux.
///
/// Deliberately not [`proc_comm`], which prefers the LEADER thread's name: a
/// thread inherits `comm` from its creator at `clone` time and keeps it, so
/// renaming the main thread does not rename its siblings, and a fallback
/// through the leader would have one `pthread_setname_np` rewrite what every
/// unnamed thread in the process reports.
fn exe_basename_comm(proc: &Process) -> String {
    let path = proc
        .try_linux()
        .map(|lp| lp.execute_path())
        .unwrap_or_default();
    if path.is_empty() {
        exec_comm(&proc.name())
    } else {
        exec_comm(&path)
    }
}

/// A thread's own name, or the executable's basename if it never set one.
fn thread_comm(proc: &Process, thread: &Arc<Thread>) -> String {
    use crate::thread::ThreadExt;
    // try_lock: a thread tearing down may hold its own lock, and a /proc read
    // must never block on it.
    thread
        .try_lock_linux()
        .map(|lt| lt.comm.clone())
        .filter(|c| !c.is_empty())
        .map(|c| set_comm(&c))
        .unwrap_or_else(|| exe_basename_comm(proc))
}

/// `/proc/<pid>/stat`, and `/proc/<pid>/task/<tid>/stat` when `thread` names
/// one.
///
/// Linux serves both from `do_task_stat`, with `whole` deciding which fields
/// describe the task and which the thread group. The per-thread fields are
/// the ones a reader opened a `task/<tid>/stat` to see: the tid in field 1,
/// that thread's name, state, CPU times, scheduling attributes and last CPU.
/// Everything built on the address space -- `vsize`, `rss`, `starttime`, the
/// job-control ids -- is shared by every thread of the process and stays the
/// process's, as it is in Linux.
///
/// Serving the process's `stat` under every tid, as this first did, is what a
/// thread directory exists to avoid: each tid reported the leader's name,
/// the leader's state and the CPU time of all the threads at once, so the one
/// question `task/<tid>/stat` answers -- which thread is burning the CPU, and
/// in what state -- could not be asked.
fn proc_task_stat(proc: &Process, thread: Option<&Arc<Thread>>) -> String {
    let pid = match thread {
        Some(t) => t.id(),
        None => proc.id(),
    };
    let comm = match thread {
        Some(t) => thread_comm(proc, t),
        None => proc_comm(proc),
    };
    let state = match thread {
        Some(t) => task_state_char(proc, t.state()),
        None => proc_state_char(proc),
    };
    let ppid = proc_ppid(proc);

    // Field 20 is the thread-group count, and Linux reports it on a thread's
    // own `stat` too: it describes the group the task belongs to.
    let nthreads = crate::process::task_count(proc) as i64;
    // priority(18)/nice(19)/rt_priority(40)/policy(41) are the task's own, so
    // they come from `thread` when there is one and from the leader
    // otherwise. Per proc(5): for real-time policies the priority field is
    // `-1 - rt_priority`; for the fair policies it is `20 + nice`.
    let first_thread = match thread {
        Some(t) => Some(t.clone()),
        None => proc_first_thread(proc),
    };
    let (priority, nice, rt_priority, policy) = match first_thread.as_ref() {
        Some(t) => {
            let rt = t.sched_rt_priority() as i64;
            let n = t.sched_nice() as i64;
            let prio = if t.sched_is_realtime() {
                -1 - rt
            } else {
                20 + n
            };
            (prio, n, rt, t.sched_policy() as i64)
        }
        None => (20, 0, 0, 0),
    };

    // Fields 14/15 (utime/stime): USER_HZ (100 Hz) ticks of user-/kernel-mode
    // CPU time, live threads plus whatever `dead_threads_(sys_)time` already
    // credited from threads that already exited. Both accumulators are real
    // measured CPU time (see `ThreadSwitchFuture::poll` in zircon-object) —
    // not wall-clock time a blocked/waiting thread happened to sit for.
    //
    // On a thread's own `stat` they are that thread's alone: `do_task_stat`
    // sums the group's only when `whole` is set, and the exited threads
    // `dead_threads_time` carries belong to the group, not to this task.
    const NS_PER_TICK: u64 = 10_000_000; // 1e7 ns = 10 ms = 1 / USER_HZ(100)
    let (utime_ns, stime_ns) = match thread {
        Some(t) => (t.get_time(), t.get_sys_time()),
        None => proc.cpu_time_ns(),
    };
    let utime = (utime_ns / NS_PER_TICK) as i64;
    let stime = (stime_ns / NS_PER_TICK) as i64;
    // Fields 10/11 (minflt/cminflt): the same split, and the reaped
    // children's for the whole group even on a thread's own `stat`.
    let minflt = thread.map_or_else(|| proc.minor_faults(), |t| t.minor_faults()) as i64;
    let cminflt = proc
        .try_linux()
        .map_or(0, |lp| lp.children_usage().minor_faults) as i64;

    // Fields 16/17 (cutime/cstime), 22 (starttime), 23 (vsize) and 24 (rss):
    // `do_task_stat` publishes the reaped children's times, the task's
    // `start_boottime` in clock ticks, `mm->total_vm` in BYTES and
    // `get_mm_rss` in PAGES. All five read 0 here while `status`, `statm`,
    // `getrusage(RUSAGE_CHILDREN)` and `times()` had the numbers, so `ps
    // aux` showed VSZ 0 and RSS 0 for every process, `ps -o etime` the age
    // of the machine, and `top`'s TIME+ never counted a finished child.
    let (cutime_ns, cstime_ns) = proc
        .try_linux()
        .map(|lp| lp.children_cpu_ns())
        .unwrap_or((0, 0));
    let cutime = (cutime_ns / NS_PER_TICK) as i64;
    let cstime = (cstime_ns / NS_PER_TICK) as i64;
    let starttime = proc
        .try_linux()
        .map(|lp| (lp.start_time_ns() / NS_PER_TICK) as i64)
        .unwrap_or(0);
    // `rss` is the page table's count, as `VmRSS:` is (see `status.rs`):
    // the committed pages of the objects mapped include cache this process
    // never touched.
    // `vsize` is the size of the mappings, not what is committed in them:
    // counting the committed pages of every object mapped made each read
    // of this file cost in proportion to the address space, and a monitor
    // (`top`, the `sysinfo` crate) reads it once per THREAD.
    let vmar = proc.vmar();
    let vsize_bytes = vmar.mapped_bytes_in(0, usize::MAX) as u64;
    let (vsize, rss) = stat_memory_fields(vsize_bytes, vmar.resident_bytes() as u64);

    // Field 39 (processor): the CPU this task last ran on -- the thread's own
    // when one was named, the leader's otherwise.
    let processor = first_thread
        .as_ref()
        .map(|t| t.last_cpu() as i64)
        .unwrap_or(0);

    // Field 38 (exit_signal): what the parent is sent when this task dies,
    // `SIGCHLD` unless `clone` named another. `copy_process` gives every
    // `CLONE_THREAD` task -1, so a thread other than the leader reads -1.
    let exit_signal = match thread {
        Some(t) if !proc_first_thread(proc).is_some_and(|f| Arc::ptr_eq(&f, t)) => -1,
        _ => proc.try_linux().map_or(0, |lp| lp.exit_signal() as i64),
    };

    // Job-control ids (proc(5) fields 5-8): the effective pgid/sid resolve the
    // "0 = own pid" convention. Keyed by the PROCESS id even on a thread's
    // `stat`: a thread has no process group or session of its own, and `pid`
    // above may be a tid.
    let tgid = proc.id();
    let pgrp = crate::process::get_process_pgid(tgid).unwrap_or(tgid) as i64;
    let session = crate::process::get_process_sid(tgid).unwrap_or(tgid) as i64;
    // tty_nr and tpgid are the process's CONTROLLING terminal and that
    // terminal's foreground group, `(0, -1)` with none (`do_task_stat`). They
    // were the VT the process was started on, for every process: daemons
    // showed as `tty1`, a shell in foot as `tty1` and not `pts/0`, and `ps`
    // with no arguments, which selects by the caller's tty, listed them all.
    // `ps` prints `+` in its STAT column for the process whose pgrp equals
    // its tty's tpgid, so both fields have to describe the same terminal.
    let (tty_nr, tpgid) = proc
        .try_linux()
        .map(crate::fs::ctty::stat_fields)
        .unwrap_or((0, -1));

    // Fields 5..=52 of /proc/[pid]/stat (proc(5)); 0 where not tracked. Indexed
    // by `field - 5` to keep the field numbers obvious.
    let mut rest = [0i64; 48];
    rest[0] = pgrp; // field 5 (pgrp): first entry of the 5-indexed tail
    rest[6 - 5] = session;
    rest[7 - 5] = tty_nr;
    rest[8 - 5] = tpgid;
    // Field 9, `task->flags`: a zombie has run `do_exit`, which set
    // `PF_EXITING` (gVisor `ZombieIsExiting`).
    rest[9 - 5] = if matches!(state, 'Z' | 'X') {
        PF_EXITING
    } else {
        0
    };
    rest[10 - 5] = minflt;
    rest[11 - 5] = cminflt;
    rest[14 - 5] = utime;
    rest[15 - 5] = stime;
    rest[16 - 5] = cutime;
    rest[17 - 5] = cstime;
    rest[18 - 5] = priority;
    rest[19 - 5] = nice;
    rest[20 - 5] = nthreads;
    rest[22 - 5] = starttime;
    rest[23 - 5] = vsize;
    rest[24 - 5] = rss;
    rest[38 - 5] = exit_signal;
    rest[39 - 5] = processor;
    rest[40 - 5] = rt_priority;
    rest[41 - 5] = policy;
    layout::fill_stat(&mut rest, layout::Mm::of(proc), may_read_innards_of(proc));

    // `do_task_stat` calls `proc_task_name(m, task, false)`: field 2 is the
    // name as it is, unescaped (only `status` escapes it). A reader splits
    // after the last `)`, which is what makes that work.
    // Field 25 (rsslim) is `RLIMIT_RSS` in bytes, and unsigned: no limit
    // is `RLIM_INFINITY`, all ones, where 0 is what this said (gVisor
    // `ProcPidStatTest.HasBasicFields`).
    let rsslim = proc
        .try_linux()
        .and_then(|l| l.rlimit(crate::process::RLIMIT_RSS, None, false).ok())
        .map_or(u64::MAX, |l| l.cur);
    let mut out = format!("{} ({}) {} {}", pid, comm, state, ppid);
    for (i, v) in rest.iter().enumerate() {
        if i == 25 - 5 {
            let _ = write!(out, " {}", rsslim);
        } else {
            let _ = write!(out, " {}", v);
        }
    }
    out.push('\n');
    out
}

/// `PF_EXITING`, in field 9 of a stat line.
const PF_EXITING: i64 = 0x4;

/// The page size `/proc` reports memory in.
///
/// `statm` is in pages, and so is field 24 of `stat`, and `ps` turns them
/// back into bytes by multiplying by the page size `sysconf` gave it -- so
/// this has to be the kernel's own. It was written twice in this file, once
/// as `PAGE` and once as `PAGE_KB`: a name that says kilobytes and held
/// bytes.
const PROC_PAGE_SIZE: u64 = 4096;

/// Fields 23 and 24 of `/proc/<pid>/stat` from the task's memory totals:
/// `vsize` is `mm->total_vm << PAGE_SHIFT`, in BYTES, and `rss` is
/// `get_mm_rss(mm)`, in PAGES (`do_task_stat`, `fs/proc/array.c`). The two
/// units differ, and `ps` divides the first by 1024 and multiplies the
/// second by the page size, so a byte count in `rss` would show every
/// process at four thousand times its size.
fn stat_memory_fields(mapped_bytes: u64, resident_bytes: u64) -> (i64, i64) {
    (
        mapped_bytes as i64,
        (resident_bytes / PROC_PAGE_SIZE) as i64,
    )
}

/// `/proc/<pid>/statm`: memory usage in PAGES — "size resident shared text
/// lib data dt" per proc.rst. Linux zeroes lib and dt; text is the code's
/// range, not clamped as `VmExe:` is, and data is `data_vm + stack_vm`
/// (`task_statm`). `ps` computes RSS from field 2.
fn proc_pid_statm(proc: &Process) -> String {
    let vmar = proc.vmar();
    let stats = vmar.get_task_stats();
    let size = stats.mapped_bytes() / PROC_PAGE_SIZE;
    // `resident` is `get_mm_rss`, the page table's count, as `VmRSS:` is
    // (see `status.rs`). The page table does not tell shared pages from
    // private ones, so `shared` stays the objects' shared pages, held to no
    // more than what is resident: Linux's `MM_FILEPAGES + MM_SHMEMPAGES` is a
    // part of the RSS, never more.
    let resident = vmar.resident_bytes() as u64 / PROC_PAGE_SIZE;
    let shared = (stats.shared_bytes() / PROC_PAGE_SIZE).min(resident);
    // A dump the heap cannot hold counts as no rows: a `read` of this
    // file must not be a kernel panic (see `proc_pid_maps`).
    let rows = vmar.try_mappings_dump().unwrap_or_default();
    let sizes = layout::Sizes::of(&rows, layout::Mm::of(proc).as_ref());
    let (text, data) = (sizes.text as u64, (sizes.data + sizes.stack) as u64);
    alloc::format!(
        "{} {} {} {} 0 {} 0\n",
        size,
        resident,
        shared,
        text / PROC_PAGE_SIZE,
        data / PROC_PAGE_SIZE
    )
}

fn proc_pid_cmdline(proc: &Process) -> Vec<u8> {
    // A zombie has no memory left to read its arguments from
    // (`get_mm_cmdline` finds no `mm`), and the empty file is what makes `ps`
    // print it as `[name] <defunct>`.
    if let Status::Exited(_) = proc.status() {
        return Vec::new();
    }
    let lp = match proc.try_linux() {
        Some(lp) => lp,
        None => return Vec::new(),
    };
    let args = lp.cmdline();
    if !args.is_empty() {
        let mut out = Vec::new();
        for arg in args.iter() {
            out.extend_from_slice(arg.as_bytes());
            out.push(0);
        }
        return out;
    }
    let path = lp.execute_path();
    let mut out = path.into_bytes();
    out.push(0);
    out
}

/// A minimal `procfs` with a few common files.
pub struct ProcFS;

impl ProcFS {
    /// Create a new procfs instance.
    pub fn new() -> Self {
        Self
    }
}

impl FileSystem for ProcFS {
    fn sync(&self) -> Result<()> {
        Ok(())
    }

    fn root_inode(&self) -> Arc<dyn INode> {
        PROC_ROOT.clone()
    }

    fn info(&self) -> FsInfo {
        // Virtual FS: report conservative, non-zero values.
        // ftype must be PROC_SUPER_MAGIC: systemd's proc_mounted() (and thus
        // Ubuntu libseat/libsystemd) rejects any other magic as "not mounted".
        FsInfo {
            bsize: 4096,
            frsize: 4096,
            blocks: 0,
            bfree: 0,
            bavail: 0,
            files: 0,
            ffree: 0,
            namemax: 255,
            ftype: rcore_fs::vfs::PROC_SUPER_MAGIC,
        }
    }
}

struct ProcRootINode;

/// The pids `/proc` lists, sorted, and when they were taken (ns).
static ROOT_PIDS: lock::Mutex<Option<(Vec<u64>, u64)>> = lock::Mutex::new(None);

/// How long a listing of `/proc` reuses its snapshot of the pids.
const ROOT_PIDS_TTL_NS: u64 = 50_000_000;

/// The entry of `/proc` at the place `at` or the first after it, and the
/// place after that one, as `served::entry_at` answers for a served
/// directory. `None` for any other inode.
///
/// A place past the fixed entries is `fixed + pid`, as Linux's `f_pos` is
/// `TGID_OFFSET + tgid` (`proc_pid_readdir`): a listing resumes at the first
/// pid at or above it. Each entry used to be found by index in a process
/// list rebuilt for that entry -- two walks of the whole job tree per name,
/// O(P^2) for the listing -- and a process that exited mid-listing shifted
/// every later one down under the index, so one live pid was skipped. The
/// pids come from a sorted snapshot, retaken at the start of the pid part of
/// a listing or once it is [`ROOT_PIDS_TTL_NS`] old.
pub(super) fn root_entry_at(
    inode: &dyn INode,
    at: usize,
) -> Option<Result<(Metadata, String, usize)>> {
    inode.downcast_ref::<ProcRootINode>()?;
    let fixed = 2 + PROC_ROOT_STATIC.len();
    if at < fixed {
        return Some(
            inode
                .get_entry_with_metadata(at)
                .map(|(m, n)| (m, n, at + 1)),
        );
    }
    let now = kernel_hal::timer::timer_now().as_nanos() as u64;
    let from = (at - fixed) as u64;
    let pid = {
        let mut cache = ROOT_PIDS.lock();
        let fresh = matches!(&*cache, Some((_, t)) if now.saturating_sub(*t) < ROOT_PIDS_TTL_NS);
        if at == fixed || !fresh {
            let mut pids: Vec<u64> = pid_dir_processes().iter().map(|p| p.id()).collect();
            pids.sort_unstable();
            pids.dedup();
            *cache = Some((pids, now));
        }
        let pids = &cache.as_ref().unwrap().0;
        match pids.get(pids.partition_point(|&p| p < from)) {
            Some(&pid) => pid,
            None => return Some(Err(FsError::EntryNotFound)),
        }
    };
    Some(
        (ProcPidDirINode { pid })
            .metadata()
            .map(|meta| (meta, alloc::format!("{}", pid), fixed + pid as usize + 1)),
    )
}

impl ProcRootINode {
    fn entry_name(id: usize) -> Result<String> {
        match id {
            0 => Ok(String::from(".")),
            1 => Ok(String::from("..")),
            i if i - 2 < PROC_ROOT_STATIC.len() => Ok(PROC_ROOT_STATIC[i - 2].into()),
            i => {
                let idx = i - 2 - PROC_ROOT_STATIC.len();
                let procs = pid_dir_processes();
                if idx >= procs.len() {
                    return Err(FsError::EntryNotFound);
                }
                Ok(alloc::format!("{}", procs[idx].id()))
            }
        }
    }
}

impl INode for ProcRootINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        // `net`, `sysvipc`, `sys` and `perf`, plus a `/proc/<pid>` per live
        // process -- which is why Linux's `/proc` nlink moves as processes come
        // and go (`proc_root_getattr`: `nlink + nr_processes()`).
        Ok(dir_metadata(PROC_ROOT_INO, 4 + pid_dir_processes().len()))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcFS)
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." | ".." => Ok(PROC_ROOT.clone()),
            "net" => Ok(PROC_NET_DIR.clone()),
            "sysvipc" => Ok(PROC_SYSVIPC_DIR.clone()),
            "meminfo" => Ok(PROC_MEMINFO.clone()),
            "syscalls" => Ok(PROC_SYSCALLS.clone()),
            "cmdline" => Ok(PROC_CMDLINE.clone()),
            "memhogs" => Ok(PROC_MEMHOGS.clone()),
            "kheap" => Ok(PROC_KHEAP.clone()),
            "cpuinfo" => Ok(PROC_CPUINFO.clone()),
            "swaps" => Ok(PROC_SWAPS.clone()),
            "uptime" => Ok(PROC_UPTIME.clone()),
            // A link to `self/mounts`, as on Linux since 2.6.25: each
            // process sees its own mount namespace (gVisor `IsSymlink`).
            "mounts" => Ok(Arc::new(ProcFixedLinkINode {
                inode: 1005,
                target: "self/mounts",
            })),
            "devices" => Ok(PROC_DEVICES.clone()),
            "stat" => Ok(PROC_STAT.clone()),
            "loadavg" => Ok(PROC_LOADAVG.clone()),
            "locks" => Ok(Arc::new(ProcSeqINode {
                inode: 186,
                generate: locks::content,
            })),
            "diskstats" => Ok(PROC_DISKSTATS.clone()),
            "interrupts" => Ok(PROC_INTERRUPTS.clone()),
            "sys" => Ok(PROC_SYS_DIR.clone()),
            "version" => Ok(PROC_VERSION.clone()),
            "perf" => Ok(PROC_PERF_DIR.clone()),
            "hunter" => Ok(PROC_HUNTER.clone()),
            "hunter_scan" => Ok(PROC_HUNTER_SCAN.clone()),
            "hunter_net" => Ok(PROC_HUNTER_NET.clone()),
            "hunter_feed" => Ok(PROC_HUNTER_FEED.clone()),
            "hunter_firewall" => Ok(PROC_HUNTER_FIREWALL.clone()),
            "hunter_boot" => Ok(PROC_HUNTER_BOOT.clone()),
            "filesystems" => Ok(PROC_FILESYSTEMS.clone()),
            "gpudbg" => Ok(PROC_GPUDBG.clone()),
            "stalls" => Ok(PROC_STALLS.clone()),
            "present" => Ok(PROC_PRESENT.clone()),
            "oops" => Ok(PROC_OOPS.clone()),
            "hung" => Ok(PROC_HUNG.clone()),
            "gpustep5" => Ok(PROC_GPUSTEP5.clone()),
            "gpustep6" => Ok(PROC_GPUSTEP6.clone()),
            "gpustep7" => Ok(PROC_GPUSTEP7.clone()),
            "gpustep8" => Ok(PROC_GPUSTEP8.clone()),
            "gpustep9" => Ok(PROC_GPUSTEP9.clone()),
            "gpustep10" => Ok(PROC_GPUSTEP10.clone()),
            "gpuready" => Ok(PROC_GPUREADY.clone()),
            "gpulink" => Ok(PROC_GPULINK.clone()),
            "gpustep14" => Ok(PROC_GPUSTEP14.clone()),
            "gpustep15" => Ok(PROC_GPUSTEP15.clone()),
            "gpustep16" => Ok(PROC_GPUSTEP16.clone()),
            "gpustep17" => Ok(PROC_GPUSTEP17.clone()),
            "gpustep18" => Ok(PROC_GPUSTEP18.clone()),
            "gpustep19" => Ok(PROC_GPUSTEP19.clone()),
            "gpustep20" => Ok(PROC_GPUSTEP20.clone()),
            "gpustep21" => Ok(PROC_GPUSTEP21.clone()),
            "gpustep22" => Ok(PROC_GPUSTEP22.clone()),
            "gpustep23" => Ok(PROC_GPUSTEP23.clone()),
            "gpuinit" => Ok(PROC_GPUINIT.clone()),
            "gpubench" => Ok(PROC_GPUBENCH.clone()),
            "gpuedid" => Ok(PROC_GPUEDID.clone()),
            "gpusnd" => Ok(PROC_GPUSND.clone()),
            "gpusurvive" => Ok(PROC_GPUSURVIVE.clone()),
            "gpucefill" => Ok(PROC_GPUCEFILL.clone()),
            "gpucefillp2p" => Ok(PROC_GPUCEFILLP2P.clone()),
            "gpuroles" => Ok(PROC_GPUROLES.clone()),
            "usbhid" => Ok(PROC_USBHID.clone()),
            "gpudump" => Ok(PROC_GPUDUMP.clone()),
            "bootprofile" => Ok(PROC_BOOTPROFILE.clone()),
            "kbd" => Ok(PROC_KBD.clone()),
            "udrivers" => Ok(PROC_UDRIVERS.clone()),
            "udevices" => Ok(PROC_UDEVICES.clone()),
            "switch_root" => Ok(PROC_SWITCH_ROOT.clone()),
            "self" => Ok(PROC_SELF_SYM.clone()),
            "thread-self" => Ok(Arc::new(ProcSelfSymINode { thread: true })),
            name => {
                if let Some(pid) = proc_name_to_int(name) {
                    if crate::process::find_task(pid as _).is_some() {
                        return Ok(Arc::new(ProcPidDirINode { pid }));
                    }
                    // A thread's tid is found too, though not listed
                    // (`proc_pid_lookup` looks up any task, not a leader).
                    if let Some((proc, _)) = crate::process::find_thread(pid as _) {
                        return Ok(tid_top::of(proc.id(), pid));
                    }
                }
                Err(FsError::EntryNotFound)
            }
        }
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        Self::entry_name(id)
    }
}

/// Inode numbers of `/proc/<pid>` and everything under it.
///
/// Linux gives every one of those a number of its own (`proc_pid_make_inode`
/// takes a fresh one per entry). Here the directory was `100 + pid`, every
/// file under it `200 + pid` whatever the file, and `fd` `40 + pid`, all on
/// device 0 with the fixed files of `/proc` living in 10..=999: `/proc/1`
/// was the same (dev, ino) as a fixed file, `/proc/61/fd` as `/proc/1`, and
/// `/proc/<pid>/stat`, `status`, `cmdline`, `environ`... were one inode to
/// every tool that compares files by identity (`cmp`, `diff`, `cp`, `tar`,
/// `[ a -ef b ]`), which then takes them for the same file without reading.
///
/// The numbers start above every fixed one and leave `PID_INODE_SLOTS` per
/// process: slot 0 is the directory, the rest its entries.
pub(crate) const PID_INODE_BASE: usize = 0x1_0000;
pub(crate) const PID_INODE_SLOTS: usize = 48;
/// Slot of `/proc/<pid>/fd` (`proc_self.rs`); the files use their kind's.
pub(crate) const PID_FD_DIR_SLOT: usize = 10;
/// Slot of `/proc/<pid>/task`.
pub(crate) const PID_TASK_DIR_SLOT: usize = 11;
/// Slot of `/proc/<pid>/fdinfo` (`proc_self/fdinfo.rs`).
pub(crate) const PID_FDINFO_DIR_SLOT: usize = 13;
/// Slots of `/proc/<pid>/exe`, `cwd` and `root` (`proc_self.rs`), which were
/// all inode 0: a listing gave them `d_ino` 0, which a glibc older than 2.37
/// takes for a deleted entry and skips.
pub(crate) const PID_EXE_SLOT: usize = 14;
pub(crate) const PID_CWD_SLOT: usize = 15;
pub(crate) const PID_ROOT_SLOT: usize = 16;
/// Slot of `/proc/<pid>/ns`; its links take the slots after it (`ns.rs`).
pub(crate) const PID_NS_DIR_SLOT: usize = 25;

pub(crate) fn pid_inode(pid: u64, slot: usize) -> usize {
    debug_assert!(slot < PID_INODE_SLOTS);
    PID_INODE_BASE + (pid as usize) * PID_INODE_SLOTS + slot
}

/// Inode numbers of `/proc/<pid>/task/<tid>` and the files under it.
///
/// They have to miss both the fixed `/proc` numbers (10..=999) and the whole
/// per-pid range, which `pid_inode` can take as high as
/// `PID_INODE_BASE + pid_max * PID_INODE_SLOTS` -- `pid_max` is 4194304 here,
/// so that range ends just past `0xC00_0000`. This one starts above it and
/// leaves `TID_INODE_SLOTS` per thread: slot 0 is the directory, the rest its
/// files.
const TID_INODE_BASE: usize = 0x1000_0000;
const TID_INODE_SLOTS: usize = 8;

fn tid_inode(tid: u64, slot: usize) -> usize {
    debug_assert!(slot < TID_INODE_SLOTS);
    TID_INODE_BASE + (tid as usize) * TID_INODE_SLOTS + slot
}

/// `/proc/<pid>/` — `stat`, `cmdline`, `status` for BusyBox `ps`.
struct ProcPidDirINode {
    pid: u64,
}

/// `/proc/<pid>`, which is what `/proc/<pid>/fd`'s `..` names.
///
/// `proc_self::ProcSelfFdDir` serves that `fd` directory for any pid and lives
/// in another module, so it needs a way to name its parent.
pub(crate) fn pid_dir_inode(pid: u64) -> Arc<dyn INode> {
    Arc::new(ProcPidDirINode { pid })
}

impl ProcPidDirINode {
    fn process(&self) -> Option<Arc<Process>> {
        crate::process::find_task(self.pid as _)
    }

    /// `EACCES` unless the caller may read this process's innards.
    ///
    /// Answered at lookup, which is where Linux answers it too (`open` on the
    /// file, `readlink` on the symlink): the name stays in the directory
    /// listing, so this is "you may not read that", not "there is no such
    /// file".
    fn check_read_innards(&self) -> Result<()> {
        let proc = self.process().ok_or(FsError::EntryNotFound)?;
        if may_read_innards_of(&proc) {
            Ok(())
        } else {
            Err(FsError::NoPermission)
        }
    }

    fn entries() -> [&'static str; 33] {
        [
            ".",
            "..",
            "stat",
            "cmdline",
            "status",
            "perf",
            "maps",
            "fd",
            "fdinfo",
            "comm",
            "environ",
            "statm",
            "exe",
            "threads",
            "task",
            "cwd",
            "root",
            "limits",
            "auxv",
            "oom_score_adj",
            "oom_adj",
            "oom_score",
            "mounts",
            "mountinfo",
            "kmem",
            "kmem_limit",
            "ns",
            "uid_map",
            "gid_map",
            "setgroups",
            "io",
            "coredump_filter",
            "smaps",
        ]
    }
}

impl INode for ProcPidDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(owner::of_pid(
            self.pid,
            Metadata {
                dev: dev(),
                inode: pid_inode(self.pid, 0),
                size: 0,
                blk_size: BLOCK_SIZE,
                blocks: 0,
                atime: Timespec { sec: 0, nsec: 0 },
                mtime: Timespec { sec: 0, nsec: 0 },
                ctime: Timespec { sec: 0, nsec: 0 },
                type_: FileType::Dir,
                mode: 0o555,
                // `.`, the name in `/proc`, and the `..` of `fd`, `fdinfo` and
                // `task`.
                nlinks: 5,
                uid: 0,
                gid: 0,
                rdev: 0,
            },
        ))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcFS)
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        if self.process().is_none() {
            return Err(FsError::EntryNotFound);
        }
        match name {
            "." => Ok(Arc::new(ProcPidDirINode { pid: self.pid })),
            ".." => Ok(PROC_ROOT.clone()),
            "stat" => Ok(Arc::new(ProcPidFileINode {
                pid: self.pid,
                kind: ProcPidFileKind::Stat,
            })),
            "cmdline" => Ok(Arc::new(ProcPidFileINode {
                pid: self.pid,
                kind: ProcPidFileKind::Cmdline,
            })),
            "status" => Ok(Arc::new(ProcPidFileINode {
                pid: self.pid,
                kind: ProcPidFileKind::Status,
            })),
            "perf" => Ok(Arc::new(ProcPidFileINode {
                pid: self.pid,
                kind: ProcPidFileKind::Perf,
            })),
            "maps" => Ok(Arc::new(ProcPidFileINode {
                pid: self.pid,
                kind: ProcPidFileKind::Maps,
            })),
            "smaps" => Ok(Arc::new(ProcPidFileINode {
                pid: self.pid,
                kind: ProcPidFileKind::Smaps,
            })),
            // Reuse the /proc/self/fd directory for any pid: it resolves the
            // fd table of the process it is handed at lookup time.
            "fd" => {
                self.check_read_innards()?;
                Ok(Arc::new(super::proc_self::ProcSelfFdDir {
                    process: self.process().ok_or(FsError::EntryNotFound)?,
                    listing: Default::default(),
                }))
            }
            "fdinfo" => {
                self.check_read_innards()?;
                Ok(Arc::new(super::proc_self::ProcFdInfoDir {
                    process: self.process().ok_or(FsError::EntryNotFound)?,
                    listing: Default::default(),
                }))
            }
            "comm" => Ok(Arc::new(ProcPidFileINode {
                pid: self.pid,
                kind: ProcPidFileKind::Comm,
            })),
            "environ" => Ok(Arc::new(ProcPidFileINode {
                pid: self.pid,
                kind: ProcPidFileKind::Environ,
            })),
            "statm" => Ok(Arc::new(ProcPidFileINode {
                pid: self.pid,
                kind: ProcPidFileKind::Statm,
            })),
            "threads" => Ok(Arc::new(ProcPidFileINode {
                pid: self.pid,
                kind: ProcPidFileKind::Threads,
            })),
            "limits" => Ok(Arc::new(ProcPidFileINode {
                pid: self.pid,
                kind: ProcPidFileKind::Limits,
            })),
            "io" => Ok(Arc::new(ProcPidFileINode {
                pid: self.pid,
                kind: ProcPidFileKind::Io,
            })),
            "auxv" => Ok(Arc::new(ProcPidFileINode {
                pid: self.pid,
                kind: ProcPidFileKind::Auxv,
            })),
            "kmem" | "kmem_limit" => Ok(Arc::new(ProcPidFileINode {
                pid: self.pid,
                kind: match name {
                    "kmem" => ProcPidFileKind::Kmem,
                    _ => ProcPidFileKind::KmemLimit,
                },
            })),
            "coredump_filter" => Ok(Arc::new(ProcPidFileINode {
                pid: self.pid,
                kind: ProcPidFileKind::CoredumpFilter,
            })),
            "oom_score_adj" | "oom_adj" | "oom_score" => Ok(Arc::new(ProcPidFileINode {
                pid: self.pid,
                kind: match name {
                    "oom_score_adj" => ProcPidFileKind::OomScoreAdj,
                    "oom_adj" => ProcPidFileKind::OomAdj,
                    _ => ProcPidFileKind::OomScore,
                },
            })),
            // `mounts_open_common`: a process that has left its namespace
            // (`exit_task_namespaces`), a zombie or a leader gone before its
            // threads, has nothing to list, and the open is `EINVAL`.
            "mounts" | "mountinfo" => {
                let proc = self.process().ok_or(FsError::EntryNotFound)?;
                let gone = crate::process::exited_leader_of(&proc).is_some();
                if gone || matches!(proc.status(), Status::Exited(_)) {
                    return Err(FsError::InvalidParam);
                }
                Ok(Arc::new(ProcPidFileINode {
                    pid: self.pid,
                    kind: match name {
                        "mounts" => ProcPidFileKind::Mounts,
                        _ => ProcPidFileKind::MountInfo,
                    },
                }))
            }
            "task" => Ok(Arc::new(ProcPidTaskDirINode { pid: self.pid })),
            "ns" => Ok(Arc::new(ns::NsDir::new(self.pid))),
            "uid_map" | "gid_map" | "setgroups" => Ok(Arc::new(
                id_map::IdMapFile::new(self.pid, name).ok_or(FsError::EntryNotFound)?,
            )),
            "exe" => {
                self.check_read_innards()?;
                let proc = self.process().ok_or(FsError::EntryNotFound)?;
                let path = proc
                    .try_linux()
                    .map(|lp| lp.execute_path())
                    .unwrap_or_default();
                Ok(Arc::new(ProcessLink::new(self.pid, Held::Program, &path)))
            }
            // The working directory and the root, which a process could not
            // see of itself or another (`pwdx`, `lsof`). There is no
            // `chroot`, so the root is everyone's.
            "cwd" | "root" => {
                self.check_read_innards()?;
                let proc = self.process().ok_or(FsError::EntryNotFound)?;
                // A zombie has neither (`exit_fs`).
                if let Status::Exited(_) = proc.status() {
                    return Err(FsError::EntryNotFound);
                }
                let (held, path) = match (name, proc.try_linux()) {
                    ("cwd", Some(lp)) => (Held::WorkingDirectory, lp.working_directory_link()),
                    _ => (Held::Root, String::from("/")),
                };
                Ok(Arc::new(ProcessLink::new(self.pid, held, &path)))
            }
            _ => Err(FsError::EntryNotFound),
        }
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        let entries = Self::entries();
        if id >= entries.len() {
            return Err(FsError::EntryNotFound);
        }
        Ok(entries[id].into())
    }
}

/// `/proc/<pid>/task` — a directory per thread, which is where every library
/// that wants to know about a *thread* rather than a process looks.
///
/// It was not here, and three well-trodden paths dead-end on that:
///
/// * Chromium's sandbox calls `fstatat(proc_fd, "self/task/", ...)` in
///   `sandbox/linux/services/thread_helpers.cc` and wraps it in a `PCHECK`,
///   so the miss is not a fallback but a **`FATAL` abort** of the zygote:
///   "Check failed: . : No such file or directory (2)". With the zygote dead
///   every `GPU process launch failed: error_code=1002`, and the browser
///   finishes with "GPU process isn't usable. Goodbye." and a
///   `Trace/breakpoint trap`.
/// * glibc's `pthread_setname_np`/`pthread_getname_np` open
///   `/proc/self/task/<tid>/comm` (musl's do too), so naming a thread failed
///   with `ENOENT` for every program that did not go through
///   `prctl(PR_SET_NAME)` on itself.
/// * Anything counting threads by reading the directory -- Java, Go and the
///   sanitizers all do -- saw none.
///
/// `nlinks` is the one number that carries meaning here: Linux reports
/// `2 + <threads>` (`.`, the name in `/proc/<pid>`, and one `..` per thread
/// directory), and chromium reads exactly that to decide whether it is
/// single-threaded (`st_nlink == 3`) before it forks. Reporting a constant
/// would make every process look single-threaded, which is the opposite of
/// the check's purpose, so it is counted live.
struct ProcPidTaskDirINode {
    pid: u64,
}

impl ProcPidTaskDirINode {
    fn process(&self) -> Option<Arc<Process>> {
        crate::process::find_task(self.pid as _)
    }

    fn tids(&self) -> Vec<u64> {
        self.process()
            .map(|p| crate::process::task_ids(&p))
            .unwrap_or_default()
    }
}

impl INode for ProcPidTaskDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        if self.process().is_none() {
            return Err(FsError::EntryNotFound);
        }
        // A live process always has at least the thread that is running, so
        // the floor is 1 -- `st_nlink` of 2 would say "a task with no tasks",
        // which is both impossible and below the `CHECK_LE(3, nlink)` every
        // reader of this directory makes.
        let threads = self.tids().len().max(1);
        Ok(owner::of_pid(
            self.pid,
            dir_metadata(pid_inode(self.pid, PID_TASK_DIR_SLOT), threads),
        ))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcFS)
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        if self.process().is_none() {
            return Err(FsError::EntryNotFound);
        }
        match name {
            "." => Ok(Arc::new(ProcPidTaskDirINode { pid: self.pid })),
            ".." => Ok(pid_dir_inode(self.pid)),
            _ => {
                let tid = proc_name_to_int(name).ok_or(FsError::EntryNotFound)?;
                if !self.tids().contains(&tid) {
                    return Err(FsError::EntryNotFound);
                }
                Ok(Arc::new(ProcTidDirINode { pid: self.pid, tid }))
            }
        }
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(".".into()),
            1 => Ok("..".into()),
            _ => {
                let tids = self.tids();
                let idx = id - 2;
                if idx >= tids.len() {
                    return Err(FsError::EntryNotFound);
                }
                Ok(alloc::format!("{}", tids[idx]))
            }
        }
    }
}

/// `/proc/<pid>/task/<tid>` — the per-thread view.
///
/// `comm` is the thread's own name and is the only file here that is not the
/// process's: `stat` and `status` are served from the process, which is what
/// those readers want from a thread directory they reached by tid and is
/// closer than the `ENOENT` they got before. `comm` is writable, because
/// `pthread_setname_np` names a thread by writing to it.
///
/// The descriptors, the working directory, the root and the program are the
/// process's, which every thread here shares: `/proc/thread-self/fd/N` was
/// `ENOENT`.
struct ProcTidDirINode {
    pid: u64,
    tid: u64,
}

impl ProcTidDirINode {
    fn entries() -> [&'static str; 13] {
        [
            ".", "..", "comm", "stat", "status", "fd", "fdinfo", "cwd", "root", "exe", "io",
            "maps", "ns",
        ]
    }

    fn alive(&self) -> Result<()> {
        tid_task(self.pid, self.tid).map(|_| ())
    }
}

impl INode for ProcTidDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        let (proc, _) = tid_task(self.pid, self.tid)?;
        Ok(owner::of(&proc, dir_metadata(tid_inode(self.tid, 0), 0)))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcFS)
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        self.alive()?;
        match name {
            "." => Ok(Arc::new(ProcTidDirINode {
                pid: self.pid,
                tid: self.tid,
            })),
            ".." => Ok(Arc::new(ProcPidTaskDirINode { pid: self.pid })),
            "comm" => Ok(Arc::new(ProcTidCommINode {
                pid: self.pid,
                tid: self.tid,
            })),
            "stat" => Ok(Arc::new(ProcTidFileINode {
                pid: self.pid,
                tid: self.tid,
                kind: ProcTidFileKind::Stat,
            })),
            "status" => Ok(Arc::new(ProcTidFileINode {
                pid: self.pid,
                tid: self.tid,
                kind: ProcTidFileKind::Status,
            })),
            "io" => Ok(Arc::new(ProcTidFileINode {
                pid: self.pid,
                tid: self.tid,
                kind: ProcTidFileKind::Io,
            })),
            // What the threads of a process share.
            "fd" | "fdinfo" | "cwd" | "root" | "exe" | "maps" | "ns" => {
                pid_dir_inode(self.pid).find(name)
            }
            _ => Err(FsError::EntryNotFound),
        }
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        let entries = Self::entries();
        if id >= entries.len() {
            return Err(FsError::EntryNotFound);
        }
        Ok(entries[id].into())
    }
}

/// `/proc/<pid>/task/<tid>/{stat,status}`.
#[derive(Clone, Copy)]
enum ProcTidFileKind {
    Stat,
    Status,
    Io,
}

impl ProcTidFileKind {
    /// The file's slot in its thread's inode numbers (see `tid_inode`), none
    /// of them the directory's 0 or `comm`'s 1.
    fn slot(self) -> usize {
        match self {
            Self::Stat => 2,
            Self::Status => 3,
            Self::Io => io::TID_IO_SLOT,
        }
    }
}

struct ProcTidFileINode {
    pid: u64,
    tid: u64,
    kind: ProcTidFileKind,
}

impl ProcTidFileINode {
    fn bytes(&self) -> Result<Vec<u8>> {
        let (proc, thread) = tid_task(self.pid, self.tid)?;
        Ok(match self.kind {
            ProcTidFileKind::Stat => proc_task_stat(&proc, Some(&thread)).into_bytes(),
            ProcTidFileKind::Status => proc_task_status(&proc, Some(&thread)).into_bytes(),
            ProcTidFileKind::Io => io::thread_text(&thread).into_bytes(),
        })
    }
}

impl INode for ProcTidFileINode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        slice_read_at(&self.bytes()?, offset, buf)
    }

    fn seq_text(&self) -> Option<Result<Vec<u8>>> {
        Some(self.bytes())
    }

    /// No `->write`, so `vfs_write` says `EINVAL` (no `FMODE_CAN_WRITE`).
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::InvalidParam)
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        let (proc, _) = tid_task(self.pid, self.tid)?;
        let metadata = file_metadata(tid_inode(self.tid, self.kind.slot()), 0o444);
        Ok(owner::of(&proc, metadata))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcFS)
    }
}

/// The process and the thread behind a `/proc/<pid>/task/<tid>` path, or
/// `EntryNotFound` if either is gone -- or if the tid is live but belongs to
/// another process, which is not this directory's thread however real it is.
fn tid_task(pid: u64, tid: u64) -> Result<(Arc<Process>, Arc<Thread>)> {
    let proc = ROOT_JOB
        .find_process(pid as _)
        .ok_or(FsError::EntryNotFound)?;
    let thread = crate::process::task_of(&proc, tid).ok_or(FsError::EntryNotFound)?;
    Ok((proc, thread))
}

/// The bytes `/proc/<pid>/task/<tid>/comm` keeps from what was written to it.
///
/// `comm_write` in `fs/proc/base.c` copies at most `TASK_COMM_LEN - 1` bytes
/// and cuts the trailing newline `echo` adds, which is why
/// `echo hilo > .../comm` does not store a name ending in `\n`. Bytes that
/// are not UTF-8 become `?`, as `prctl(PR_SET_NAME)` already does here --
/// `comm` is a `String`, and a JVM cutting a multibyte name to 15 bytes
/// hands over half a character.
fn comm_from_written_bytes(bytes: &[u8]) -> String {
    use crate::thread::TASK_COMM_LEN;
    let end = bytes
        .iter()
        .position(|&b| b == 0 || b == b'\n')
        .unwrap_or(bytes.len())
        .min(TASK_COMM_LEN - 1);
    let mut comm = String::with_capacity(end);
    for chunk in bytes[..end].utf8_chunks() {
        comm.push_str(chunk.valid());
        for _ in 0..chunk.invalid().len() {
            comm.push('?');
        }
    }
    comm
}

/// `comm_write`: `thread` takes the name written, if the writer is one of
/// `proc`'s own threads. Anyone else gets `EINVAL` (`same_thread_group(
/// current, p)`); it used to be able to rename any thread of any process.
fn write_comm(proc: &Process, thread: &Thread, buf: &[u8]) -> Result<usize> {
    use crate::thread::ThreadExt;
    if !may_rename(current_process_id(), proc.id()) {
        return Err(FsError::InvalidParam);
    }
    // Whatever the offset, the whole file is the one name: Linux ignores
    // `*ppos` in `comm_write` too.
    thread.lock_linux().comm = comm_from_written_bytes(buf);
    // The caller wrote every byte it handed over, even the ones past
    // `TASK_COMM_LEN` that the kernel drops; a short count would have
    // `write(2)` loop and re-write the tail as a new name.
    Ok(buf.len())
}

/// Whether `caller` may rename a thread of `target`: only its own. No caller
/// is the kernel itself (and every host test).
fn may_rename(caller: Option<u64>, target: u64) -> bool {
    caller.is_none_or(|caller| caller == target)
}

/// `/proc/<pid>/task/<tid>/comm`.
struct ProcTidCommINode {
    pid: u64,
    tid: u64,
}

impl ProcTidCommINode {
    fn bytes(&self) -> Result<Vec<u8>> {
        let (proc, thread) = tid_task(self.pid, self.tid)?;
        Ok(alloc::format!("{}\n", thread_comm(&proc, &thread)).into_bytes())
    }
}

impl INode for ProcTidCommINode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        slice_read_at(&self.bytes()?, offset, buf)
    }

    fn seq_text(&self) -> Option<Result<Vec<u8>>> {
        Some(self.bytes())
    }

    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize> {
        let (proc, thread) = tid_task(self.pid, self.tid)?;
        write_comm(&proc, &thread, buf)
    }

    /// `O_TRUNC` leaves the name as it is: in Linux `proc_setattr` takes the
    /// size change and does nothing with it. libcuda names its threads with
    /// `fopen(".../comm", "wb")`, and the default here (ENOSYS) failed that
    /// open and `cuInit` with it, as CUDA_ERROR_OPERATING_SYSTEM (304).
    fn resize(&self, _len: usize) -> Result<()> {
        Ok(())
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: true,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        let (proc, _) = tid_task(self.pid, self.tid)?;
        Ok(owner::of(
            &proc,
            file_metadata(tid_inode(self.tid, 1), 0o644),
        ))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcFS)
    }
}

struct ProcNetDirINode;

impl ProcNetDirINode {
    /// `.` and `..` first, as `readdir` gives them and as every other
    /// directory here lists them. This was the one that left them out, so
    /// `ls -a /proc/net` showed neither and a walker that counts on finding
    /// them -- `fts(3)` uses `..` to climb back out without re-resolving the
    /// path -- got a directory shaped like nothing else in the tree. `find`
    /// answered them from `find()`, which is why a lookup by name worked and
    /// only the listing was short.
    fn entries() -> [&'static str; 11] {
        [
            ".", "..", "dev", "route", "arp", "if_inet6", "tcp", "udp", "unix", "tcp6", "udp6",
        ]
    }
}

impl INode for ProcNetDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(20, 0))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcFS)
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(PROC_NET_DIR.clone()),
            ".." => Ok(PROC_ROOT.clone()),
            "dev" => Ok(PROC_NET_DEV.clone()),
            "route" => Ok(PROC_NET_ROUTE.clone()),
            "arp" => Ok(PROC_NET_ARP.clone()),
            "if_inet6" => Ok(PROC_NET_IF_INET6.clone()),
            "tcp" => Ok(PROC_NET_TCP.clone()),
            "udp" => Ok(PROC_NET_UDP.clone()),
            "unix" => Ok(PROC_NET_UNIX.clone()),
            "tcp6" => Ok(PROC_NET_TCP6.clone()),
            "udp6" => Ok(PROC_NET_UDP6.clone()),
            _ => Err(FsError::EntryNotFound),
        }
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        let entries = Self::entries();
        if id >= entries.len() {
            return Err(FsError::EntryNotFound);
        }
        Ok(entries[id].into())
    }
}

/// `/proc/sysvipc` — per-mechanism System V IPC tables
/// (Documentation/filesystems/proc.rst): `msg`, `sem` and `shm` are what
/// `ipcs -q`, `ipcs -s` and `ipcs -m` read. Only `msg` was here, so `ipcs`
/// (and `ipcrm -a`) saw no semaphore set and no shared segment at all.
struct ProcSysvipcDirINode;

impl ProcSysvipcDirINode {
    fn entries() -> [&'static str; 5] {
        [".", "..", "msg", "sem", "shm"]
    }
}

impl INode for ProcSysvipcDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(21, 0))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcFS)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(PROC_SYSVIPC_DIR.clone()),
            ".." => Ok(PROC_ROOT.clone()),
            "msg" => Ok(PROC_SYSVIPC_MSG.clone()),
            "sem" => Ok(PROC_SYSVIPC_SEM.clone()),
            "shm" => Ok(PROC_SYSVIPC_SHM.clone()),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        let entries = Self::entries();
        if id >= entries.len() {
            return Err(FsError::EntryNotFound);
        }
        Ok(entries[id].into())
    }
}

/// `/proc/sys` — the sysctl tree: `kernel/`, `vm/` and `fs/` subtrees carrying
/// the knobs real userspace reads (Documentation/admin-guide/sysctl/).
struct ProcSysDirINode;

impl INode for ProcSysDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(40, 3))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcFS)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(PROC_SYS_DIR.clone()),
            ".." => Ok(PROC_ROOT.clone()),
            "kernel" => Ok(PROC_SYS_KERNEL_DIR.clone()),
            "vm" => Ok(PROC_SYS_VM_DIR.clone()),
            "fs" => Ok(PROC_SYS_FS_DIR.clone()),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(".".into()),
            1 => Ok("..".into()),
            2 => Ok("kernel".into()),
            3 => Ok("vm".into()),
            4 => Ok("fs".into()),
            _ => Err(FsError::EntryNotFound),
        }
    }
}

/// `/proc/sys/kernel` — identity strings (shared with `uname(2)` via
/// `crate::uname` so the views agree), process-table limits, the `random/`
/// subtree, and the knobs `perf` probes before profiling.
struct ProcSysKernelDirINode;

impl INode for ProcSysKernelDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(41, 2))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcFS)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(PROC_SYS_KERNEL_DIR.clone()),
            ".." => Ok(PROC_SYS_DIR.clone()),
            // -1 = no restrictions: let `perf` open kernel/CPU-wide events.
            "perf_event_paranoid" => Ok(PROC_PERF_PARANOID.clone()),
            "kptr_restrict" => Ok(PROC_KPTR_RESTRICT.clone()),
            "hostname" => Ok(PROC_SYS_HOSTNAME.clone()),
            "domainname" => Ok(PROC_SYS_DOMAINNAME.clone()),
            "ostype" => Ok(PROC_SYS_OSTYPE.clone()),
            "osrelease" => Ok(PROC_SYS_OSRELEASE.clone()),
            "version" => Ok(PROC_SYS_VERSION.clone()),
            "pid_max" => Ok(PROC_SYS_PID_MAX.clone()),
            "ngroups_max" => Ok(PROC_SYS_NGROUPS_MAX.clone()),
            "threads-max" => Ok(PROC_SYS_THREADS_MAX.clone()),
            "overflowuid" => Ok(PROC_SYS_OVERFLOWUID.clone()),
            "overflowgid" => Ok(PROC_SYS_OVERFLOWGID.clone()),
            "random" => Ok(PROC_SYS_KERNEL_RANDOM_DIR.clone()),
            "seccomp" => Ok(PROC_SYS_KERNEL_SECCOMP_DIR.clone()),
            "cap_last_cap" => Ok(PROC_SYS_CAP_LAST_CAP.clone()),
            "randomize_va_space" => Ok(PROC_SYS_RANDOMIZE_VA_SPACE.clone()),
            _ => ipc_sysctl::find(name).ok_or(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(".".into()),
            1 => Ok("..".into()),
            2 => Ok("perf_event_paranoid".into()),
            3 => Ok("kptr_restrict".into()),
            4 => Ok("hostname".into()),
            5 => Ok("domainname".into()),
            6 => Ok("ostype".into()),
            7 => Ok("osrelease".into()),
            8 => Ok("version".into()),
            9 => Ok("pid_max".into()),
            10 => Ok("ngroups_max".into()),
            11 => Ok("threads-max".into()),
            12 => Ok("overflowuid".into()),
            13 => Ok("overflowgid".into()),
            14 => Ok("random".into()),
            15 => Ok("seccomp".into()),
            16 => Ok("cap_last_cap".into()),
            17 => Ok("randomize_va_space".into()),
            _ => ipc_sysctl::FILES
                .get(id - 18)
                .map(|(n, _)| String::from(*n))
                .ok_or(FsError::EntryNotFound),
        }
    }
}

/// `/proc/sys/kernel/random` — `boot_id` (stable for this boot; D-Bus and
/// systemd-alikes use it to tell boots apart) and `uuid` (fresh per read).
struct ProcSysKernelRandomDirINode;

impl INode for ProcSysKernelRandomDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(59, 0))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcFS)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(PROC_SYS_KERNEL_RANDOM_DIR.clone()),
            ".." => Ok(PROC_SYS_KERNEL_DIR.clone()),
            "boot_id" => Ok(PROC_SYS_BOOT_ID.clone()),
            "uuid" => Ok(PROC_SYS_UUID.clone()),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(".".into()),
            1 => Ok("..".into()),
            2 => Ok("boot_id".into()),
            3 => Ok("uuid".into()),
            _ => Err(FsError::EntryNotFound),
        }
    }
}

/// `/proc/sys/kernel/seccomp` — `actions_avail`, what a filter may answer.
/// No `actions_logged`: nothing chooses here what is written down.
struct ProcSysKernelSeccompDirINode;

impl INode for ProcSysKernelSeccompDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(114, 0))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcFS)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(PROC_SYS_KERNEL_SECCOMP_DIR.clone()),
            ".." => Ok(PROC_SYS_KERNEL_DIR.clone()),
            "actions_avail" => Ok(PROC_SYS_SECCOMP_ACTIONS.clone()),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(".".into()),
            1 => Ok("..".into()),
            2 => Ok("actions_avail".into()),
            _ => Err(FsError::EntryNotFound),
        }
    }
}

/// `/proc/sys/vm` — memory-management sysctls allocators and daemons consult.
struct ProcSysVmDirINode;

impl INode for ProcSysVmDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(62, 0))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcFS)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(PROC_SYS_VM_DIR.clone()),
            ".." => Ok(PROC_SYS_DIR.clone()),
            "overcommit_memory" => Ok(PROC_SYS_OVERCOMMIT.clone()),
            "max_map_count" => Ok(PROC_SYS_MAX_MAP_COUNT.clone()),
            "drop_caches" => Ok(PROC_SYS_DROP_CACHES.clone()),
            "mmap_min_addr" => Ok(PROC_SYS_MMAP_MIN_ADDR.clone()),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(".".into()),
            1 => Ok("..".into()),
            2 => Ok("overcommit_memory".into()),
            3 => Ok("max_map_count".into()),
            4 => Ok("drop_caches".into()),
            5 => Ok("mmap_min_addr".into()),
            _ => Err(FsError::EntryNotFound),
        }
    }
}

/// `/proc/sys/fs` — file-table limits (`ulimit`, daemons sizing fd pools).
struct ProcSysFsDirINode;

impl INode for ProcSysFsDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(65, 2))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcFS)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(PROC_SYS_FS_DIR.clone()),
            ".." => Ok(PROC_SYS_DIR.clone()),
            "file-max" => Ok(PROC_SYS_FILE_MAX.clone()),
            "nr_open" => Ok(PROC_SYS_NR_OPEN.clone()),
            "pipe-max-size" => Ok(PROC_SYS_PIPE_MAX_SIZE.clone()),
            "inotify" => Ok(PROC_SYS_FS_INOTIFY_DIR.clone()),
            "file-nr" => Ok(PROC_SYS_FILE_NR.clone()),
            "mqueue" => Ok(Arc::new(mqueue_sysctl::ProcSysFsMqueueDirINode)),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(".".into()),
            1 => Ok("..".into()),
            2 => Ok("file-max".into()),
            3 => Ok("nr_open".into()),
            4 => Ok("pipe-max-size".into()),
            5 => Ok("inotify".into()),
            6 => Ok("file-nr".into()),
            7 => Ok("mqueue".into()),
            _ => Err(FsError::EntryNotFound),
        }
    }
}

/// `/proc/sys/fs/inotify` — the three per-user inotify limits
/// (Documentation/filesystems/inotify.rst).
///
/// Every file watcher reads them before it decides how to watch: chromium's
/// `base/files/file_path_watcher_inotify.cc` reads `max_user_watches` to size
/// its watch pool and logs
/// "Failed to read /proc/sys/fs/inotify/max_user_watches" per process when it
/// cannot; GLib, libuv, systemd, `inotifywait` and every file-sync daemon do
/// the same. Reading the knob is also how a program tells "the limit is
/// small, watch directories instead of files" from "there is no limit worth
/// worrying about", so a missing file leaves it guessing.
///
/// `Inotify` here keeps no per-user accounting, so these are what the
/// implementation actually imposes -- no ceiling -- published as the numbers
/// a current Linux ships rather than as something larger that would read as a
/// lie to anything that sizes a pool from them.
struct ProcSysFsInotifyDirINode;

impl INode for ProcSysFsInotifyDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(69, 0))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcFS)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(PROC_SYS_FS_INOTIFY_DIR.clone()),
            ".." => Ok(PROC_SYS_FS_DIR.clone()),
            "max_user_watches" => Ok(PROC_SYS_INOTIFY_MAX_USER_WATCHES.clone()),
            "max_user_instances" => Ok(PROC_SYS_INOTIFY_MAX_USER_INSTANCES.clone()),
            "max_queued_events" => Ok(PROC_SYS_INOTIFY_MAX_QUEUED_EVENTS.clone()),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(".".into()),
            1 => Ok("..".into()),
            2 => Ok("max_user_watches".into()),
            3 => Ok("max_user_instances".into()),
            4 => Ok("max_queued_events".into()),
            _ => Err(FsError::EntryNotFound),
        }
    }
}

/// Linux's own default since 5.x (`inotify_user.c`: `watches_max`).
fn proc_sys_inotify_max_user_watches_content() -> String {
    alloc::format!("{}\n", crate::fs::inotify::MAX_USER_WATCHES)
}

/// `instances_max`.
fn proc_sys_inotify_max_user_instances_content() -> String {
    String::from("128\n")
}

/// `queued_events_max`.
fn proc_sys_inotify_max_queued_events_content() -> String {
    String::from("16384\n")
}

/// The metadata of a `/proc` directory that holds `subdirs` directories of its
/// own.
///
/// `nlinks` was `0`, and a live directory with no links is not a thing a
/// filesystem may report. Two tools act on the number rather than showing it:
/// `stat` prints "Links: 0", which reads as a directory that has been removed;
/// and everything built on `fts(3)` -- `find`, `du`, `chmod -R`, `cp -r`,
/// `rm -r`, `rsync` -- subtracts 2 from it to learn how many subdirectories are
/// left to visit, and stops descending when the count runs out. That is what
/// `find -noleaf` exists to switch off, and its man page names "filesystems
/// that do not follow the Unix link convention" as the reason. So a directory
/// has to report `2 + subdirs`: one link for its own `.`, one for its name in
/// the parent, and one per child directory's `..`.
fn dir_metadata(inode: usize, subdirs: usize) -> Metadata {
    Metadata {
        dev: dev(),
        inode,
        size: 0,
        blk_size: BLOCK_SIZE,
        blocks: 0,
        atime: Timespec { sec: 0, nsec: 0 },
        mtime: Timespec { sec: 0, nsec: 0 },
        ctime: Timespec { sec: 0, nsec: 0 },
        type_: FileType::Dir,
        mode: 0o555,
        nlinks: 2 + subdirs,
        uid: 0,
        gid: 0,
        rdev: 0,
    }
}

/// The block size of everything in `/proc` (`proc_fill_super` sets
/// `s_blocksize` to 1024), where nothing takes up a block.
pub(crate) const BLOCK_SIZE: usize = 1024;

/// The `st_dev` of everything in `/proc`: a device of its own, as procfs's
/// superblock is. It was 0, which is what `/` said, so `mountpoint /proc`
/// answered that it was not one.
pub(crate) fn dev() -> usize {
    lazy_static! {
        static ref DEV: usize = rcore_fs::vfs::anon_dev();
    }
    *DEV
}

/// A file of `/proc`, which is written out when it is read and says size 0
/// until then, as in Linux. The files of `/proc/<pid>` used to say how long
/// they were, so finding that out wrote each one out whole at every `stat`,
/// and an `open` of `/proc/self/stat` did it three times.
fn file_metadata(inode: usize, mode: u16) -> Metadata {
    Metadata {
        type_: FileType::File,
        mode,
        ..link_metadata(inode, 0)
    }
}

/// A link of `/proc`: size 0 for `/proc/self` and the links of `/proc/<pid>`,
/// 64 for those of its `fd` (`proc_pid_readlink` reads the text when asked,
/// and `stat` never does).
pub(crate) fn link_metadata(inode: usize, size: usize) -> Metadata {
    Metadata {
        dev: dev(),
        inode,
        size,
        blk_size: BLOCK_SIZE,
        blocks: 0,
        atime: Timespec { sec: 0, nsec: 0 },
        mtime: Timespec { sec: 0, nsec: 0 },
        ctime: Timespec { sec: 0, nsec: 0 },
        type_: FileType::SymLink,
        mode: 0o777,
        nlinks: 1,
        uid: 0,
        gid: 0,
        rdev: 0,
    }
}

fn proc_perf_event_paranoid_content() -> String {
    String::from("-1\n")
}

fn proc_perf_syscalls_content() -> String {
    crate::perf::global_report()
}

fn proc_perf_top_content() -> String {
    crate::perf::top_report()
}

fn proc_perf_kernel_content() -> String {
    crate::perf::kernel_report()
}

fn proc_perf_cpu_content() -> String {
    crate::perf::cpu_trace_report()
}

fn proc_perf_ktop_content() -> String {
    crate::perf::ktop_report()
}

fn proc_perf_tasks_content() -> String {
    let mut out = String::new();
    let _ = writeln!(out, "eclipse perf — tasks (processes / kernel threads)");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "  {:>5} {:>4} {:<16} {:<2} {:>10} {:>12}",
        "PID", "THR", "NAME", "ST", "SYSCALLS", "TIME ms"
    );
    let mut procs = all_processes();
    procs.sort_by_key(|p| p.id());
    for proc in procs {
        let pid = proc.id();
        let comm = escaped_comm(&proc_comm(&proc));
        let state = proc_state_char(&proc);
        let nthr = crate::process::task_count(&proc);
        let (calls, ns) = proc
            .try_linux()
            .map(|lp| lp.perf().totals())
            .unwrap_or((0, 0));
        let _ = writeln!(
            out,
            "  {:>5} {:>4} {:<16} {:<2} {:>10} {:>12.3}",
            pid,
            nthr,
            comm,
            state,
            calls,
            ns as f64 / 1_000_000.0
        );
    }
    out
}

/// `/proc/perf` — a directory holding Eclipse's own observability views.
struct ProcPerfDirINode;

impl INode for ProcPerfDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(45, 0))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcFS)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(PROC_PERF_DIR.clone()),
            ".." => Ok(PROC_ROOT.clone()),
            "syscalls" => Ok(PROC_PERF_SYSCALLS.clone()),
            "tasks" => Ok(PROC_PERF_TASKS.clone()),
            "top" => Ok(PROC_PERF_TOP.clone()),
            "kernel" => Ok(PROC_PERF_KERNEL.clone()),
            "ktop" => Ok(PROC_PERF_KTOP.clone()),
            "cpu" => Ok(PROC_PERF_CPU.clone()),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(".".into()),
            1 => Ok("..".into()),
            2 => Ok("syscalls".into()),
            3 => Ok("tasks".into()),
            4 => Ok("top".into()),
            5 => Ok("kernel".into()),
            6 => Ok("ktop".into()),
            7 => Ok("cpu".into()),
            _ => Err(FsError::EntryNotFound),
        }
    }
}

/// `/proc/bootprofile` — the boot-time file-access recorder. Empty unless
/// `BOOTTRACE=<comm>` was on the kernel command line; then it holds the traced
/// process's open timeline plus a deduplicated preload list. See
/// `crate::boot_trace`.
fn proc_bootprofile_content() -> String {
    crate::boot_trace::render()
}

/// `/proc/udrivers`: the devices the kernel left to drivers in userspace,
/// one to a line as `udriver=` names each (`virtio-net@0`). Only the ones
/// that are there: a device the command line names and the machine does
/// not have is not listed, and one the kernel left unasked is. A card the
/// kernel drives and lends to the stack process (`user_stack::boot::lends`)
/// is listed too, as `kernel-net@0`. It is what init reads to know which
/// driver services have a device to claim.
fn proc_udrivers_content() -> String {
    let mut left = kernel_hal::drivers::user::reserved();
    left.extend(crate::net::user_stack::boot::lent().map(String::from));
    udrivers_lines(&left)
}

/// `/proc/udevices`: the same devices as `/proc/udrivers`, each with where
/// it sits and, for a PCI function, its identity and class, tab-separated
/// (`hda@1\tpci:0000:01:00.1\tid=10de:10f9 class=040300`). What init
/// matches a driver to a device by, and names the device's driver after:
/// where a device sits does not move from one boot to the next, as its
/// number among those of its kind can. A card the kernel drives and lends
/// to the stack process has no place of its own here (`kernel-net@0\t-`).
/// A file of its own so that what reads `/proc/udrivers` line by line, as
/// a whole name, reads it as before.
fn proc_udevices_content() -> String {
    let mut left = kernel_hal::drivers::user::described();
    left.extend(crate::net::user_stack::boot::lent().map(|card| alloc::format!("{card}\t-")));
    udrivers_lines(&left)
}

fn udrivers_lines(left: &[String]) -> String {
    left.iter().map(|device| format!("{device}\n")).collect()
}

fn proc_kptr_restrict_content() -> String {
    String::from("0\n")
}

fn proc_version_content() -> String {
    crate::uname::proc_version()
}

/// `/proc/cmdline` — the kernel boot command line, newline-terminated like
/// Linux. This is how userspace (e.g. eclipse-init picking the desktop session
/// from a `desktop=xorg`/`desktop=labwc` boot argument) reads boot options.
fn proc_cmdline_content() -> String {
    let mut s = kernel_hal::boot::cmdline();
    s.push('\n');
    s
}

fn proc_sys_hostname_content() -> String {
    alloc::format!("{}\n", crate::uname::hostname())
}

fn proc_sys_domainname_content() -> String {
    alloc::format!("{}\n", crate::uname::domainname())
}

fn proc_sys_ostype_content() -> String {
    alloc::format!("{}\n", crate::uname::OS_TYPE)
}

fn proc_sys_osrelease_content() -> String {
    alloc::format!("{}\n", crate::uname::OS_RELEASE)
}

fn proc_sys_version_content() -> String {
    alloc::format!("{}\n", crate::uname::os_version())
}

/// Highest pid value + 1; 64-bit Linux default ceiling. `ps`, container
/// runtimes and some allocators size tables from it.
fn proc_sys_pid_max_content() -> String {
    String::from("4194304\n")
}

/// NGROUPS_MAX, constant on Linux since 2.6.4.
fn proc_sys_ngroups_max_content() -> String {
    String::from("65536\n")
}

fn proc_sys_threads_max_content() -> String {
    format!(
        "{}\n",
        crate::process::max_threads(kernel_hal::mem::memory_usage().1)
    )
}

/// The UID/GID substituted for one that does not fit the caller's view of a
/// filesystem or a user namespace. Linux has had these since 2.4 and never
/// varies the default; `nobody` (65534) is the value every distro ships.
///
/// Not cosmetic: **bubblewrap reads `/proc/sys/kernel/overflowuid` before it
/// does anything else** and dies outright if it cannot:
///
///   bwrap: Can't read /proc/sys/kernel/overflowuid: No such file or directory
///
/// That killed the whole XFCE session by a long chain — Alpine's gdk-pixbuf
/// decodes every image format through out-of-process glycin loaders, glycin
/// runs each loader under bwrap, so no bwrap meant no PNG decoding, and
/// libwnck `g_assert`s on the NULL pixbuf instead of degrading.
fn proc_sys_seccomp_actions_content() -> String {
    format!("{}\n", crate::seccomp::ACTIONS_AVAIL)
}

fn proc_sys_overflowuid_content() -> String {
    String::from("65534\n")
}

fn proc_sys_overflowgid_content() -> String {
    String::from("65534\n")
}

/// Format 16 random bytes as an RFC 4122 version-4 UUID string.
fn format_uuid_v4(mut b: [u8; 16]) -> String {
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // variant 1
    alloc::format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

lazy_static! {
    /// One UUID for this boot, generated on first read. D-Bus (and everything
    /// modelled on it) reads `/proc/sys/kernel/random/boot_id` to build its
    /// per-boot machine identity, and expects the value to be stable until
    /// reboot.
    static ref BOOT_ID: String = {
        let mut bytes = [0u8; 16];
        kernel_hal::rand::fill_random(&mut bytes);
        format_uuid_v4(bytes)
    };
}

fn proc_sys_boot_id_content() -> String {
    alloc::format!("{}\n", *BOOT_ID)
}

fn proc_sys_uuid_content() -> String {
    let mut bytes = [0u8; 16];
    kernel_hal::rand::fill_random(&mut bytes);
    alloc::format!("{}\n", format_uuid_v4(bytes))
}

/// 0 = heuristic overcommit, the Linux default. Anonymous mappings here are
/// demand-paged and never charged up front, which is what 0 describes.
fn proc_sys_overcommit_content() -> String {
    String::from("0\n")
}

/// `/proc/sysvipc/msg`: the live System V message-queue table.
fn proc_sysvipc_msg_content() -> String {
    crate::ipc::msg_proc_table()
}

/// `/proc/sysvipc/sem`: the live System V semaphore-set table.
fn proc_sysvipc_sem_content() -> String {
    crate::ipc::sem_proc_table()
}

/// `/proc/sysvipc/shm`: the live System V shared-memory table.
fn proc_sysvipc_shm_content() -> String {
    crate::ipc::shm_proc_table()
}

/// `vm.max_map_count`, Linux's default and the limit the address space
/// keeps. Address-space-hungry runtimes (JVMs, wasm engines) read it to
/// size their reservation strategy.
fn proc_sys_max_map_count_content() -> String {
    alloc::format!("{}\n", zircon_object::vm::MAX_MAP_COUNT)
}

/// `/proc/sys/vm/drop_caches` reads back 0, as on Linux: it is a trigger,
/// not a setting.
fn proc_sys_drop_caches_content() -> String {
    String::from("0\n")
}

/// What `drop_caches` asks for: 1 the file caches (page cache and the ELF
/// images built from it), 2 the kernel's other caches (every direct-reclaim
/// shrinker), 3 both, and 4 nothing: it is the bit that turns off the
/// message each drop logs (`stfu |= sysctl_drop_caches & 4`). Linux's
/// sysctl is `proc_dointvec_minmax` from `SYSCTL_ONE` to `SYSCTL_FOUR`, so
/// 1 to 4 are taken and anything else is `EINVAL`; 4 used to be refused.
fn drop_caches_scope(value: &str) -> Result<(bool, bool)> {
    match value.trim() {
        "1" => Ok((true, false)),
        "2" => Ok((false, true)),
        "3" => Ok((true, true)),
        "4" => Ok((false, false)),
        _ => Err(FsError::InvalidParam),
    }
}

/// Linux's `static int stfu` in `drop_caches_sysctl_handler`: once a 4 has
/// been written, no later drop logs its line.
static DROP_CACHES_QUIET: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// `echo 3 > /proc/sys/vm/drop_caches`: give back now what the caches keep.
///
/// A program that exits returns every frame it owned, but the files it read
/// stay cached -- reported as `Cached:` and counted in `MemAvailable:`, and
/// freed on their own once memory runs short. This is the way to free them
/// before that, for a measurement that wants the machine back where it booted.
///
/// Like Linux it only drops what can be dropped: pages still mapped, or
/// shared pages whose file is gone, stay. The page cache is normally asked
/// only from the reclaim worker because its eviction may write dirty pages
/// back; a `write(2)` is a thread that may wait for that, and holds no lock
/// here.
fn store_drop_caches(value: &str) -> Result<()> {
    let (files, others) = drop_caches_scope(value)?;
    let mut freed = 0usize;
    if files {
        freed = freed.saturating_add((super::file::page_cache_reclaim::RECLAIMER.scan)(
            usize::MAX,
        ));
        freed = freed.saturating_add((super::elf_vmo_shrinker::SHRINKER.scan)(usize::MAX));
    }
    if others {
        freed = freed.saturating_add(kernel_hal::shrinker::shrink(usize::MAX));
    }
    use core::sync::atomic::Ordering;
    if value.trim() == "4" {
        DROP_CACHES_QUIET.store(true, Ordering::Relaxed);
    }
    if (files || others) && !DROP_CACHES_QUIET.load(Ordering::Relaxed) {
        log::info!("drop_caches={}: freed {} KiB", value.trim(), freed / 1024);
    }
    Ok(())
}

fn proc_sys_file_max_content() -> String {
    format!("{}\n", FILE_MAX)
}

/// fs.pipe-max-size: upper bound for fcntl(F_SETPIPE_SZ), Linux default 1 MiB.
fn proc_sys_pipe_max_size_content() -> String {
    String::from("1048576\n")
}

/// Proc file that regenerates text on each read (no snapshot in `find()`),
/// a `seq_file` on Linux: an open one reads one copy ([`INode::seq_text`]).
struct ProcSeqINode {
    inode: usize,
    generate: fn() -> String,
}

/// One `read(2)` of `bytes` starting at `offset`: the paging rule every file
/// in `/proc` follows.
///
/// It was written out three times -- here, in [`ProcSelfSymINode::read_at`]
/// and in [`ProcPidFileINode::read_at`] -- and nothing looked at any of the
/// three. A copy that ignored `offset` and always answered from the start
/// passed the whole suite, and that is not a missing corner: `read(2)` is what
/// advances the file position, so the second call asks for the rest and a
/// `cat /proc/meminfo` would repeat its first chunk for ever. Reading a
/// `/proc` file in one call is what a test does; `cat` uses a 128 KiB buffer
/// and the shell's `read` line by line.
fn slice_read_at(bytes: &[u8], offset: usize, buf: &mut [u8]) -> Result<usize> {
    if offset >= bytes.len() {
        return Ok(0);
    }
    let len = (bytes.len() - offset).min(buf.len());
    buf[..len].copy_from_slice(&bytes[offset..offset + len]);
    Ok(len)
}

fn seq_read_at(generate: fn() -> String, offset: usize, buf: &mut [u8]) -> Result<usize> {
    let content = generate();
    slice_read_at(content.as_bytes(), offset, buf)
}

impl INode for ProcSeqINode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        seq_read_at(self.generate, offset, buf)
    }

    fn seq_text(&self) -> Option<Result<Vec<u8>>> {
        Some(Ok((self.generate)().into_bytes()))
    }

    /// `proc_reg_write` with no `proc_write`: `EIO`, the "write error:
    /// Input/output error" of `echo 1 > /proc/uptime` as root.
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::DeviceError)
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(file_metadata(self.inode, 0o444))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcFS)
    }
}

/// A `/proc/sys` value that is only read: read like [`ProcSeqINode`], but no
/// `seq_file`. Linux answers each read of one at its offset (`proc_sys_read`)
/// and seeks it as a file of size 0 (`default_llseek`), so `lseek` from its
/// end is not `EINVAL` as it is for the rest of `/proc`.
struct ProcSysValueINode(ProcSeqINode);

impl INode for ProcSysValueINode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        self.0.read_at(offset, buf)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        self.0.write_at(offset, buf)
    }

    fn poll(&self) -> Result<PollStatus> {
        self.0.poll()
    }

    fn metadata(&self) -> Result<Metadata> {
        self.0.metadata()
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        self.0.fs()
    }
}

/// A writable sysctl entry: reads like [`ProcSeqINode`], and each `write(2)`
/// hands the whole payload to `store` — per-write-not-per-byte, which is how
/// `/proc/sys` files behave on Linux (`sysctl(8)` and `echo x > file` both
/// issue one write of the complete new value).
pub(crate) struct ProcSysWritableINode {
    pub(crate) inode: usize,
    pub(crate) generate: fn() -> String,
    pub(crate) store: fn(&str) -> Result<()>,
}

impl INode for ProcSysWritableINode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        seq_read_at(self.generate, offset, buf)
    }

    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize> {
        // The value is the written bytes minus the customary trailing newline
        // (`echo` appends one; `sysctl` does not).
        let text = core::str::from_utf8(buf).map_err(|_| FsError::InvalidParam)?;
        (self.store)(text.trim_end_matches('\n'))?;
        Ok(buf.len())
    }

    fn resize(&self, _len: usize) -> Result<()> {
        // Linux `/proc` and `/proc/sys` ignore truncate. Shell redirects
        // (`echo us > /proc/kbd`) open O_TRUNC, which would otherwise fail
        // with the default `NotSupported` resize and never reach write_at —
        // lunarbar's ES/US pill then flipped back on the next metrics tick.
        Ok(())
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: true,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(file_metadata(self.inode, 0o644))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcFS)
    }
}

/// `sethostname(2)`'s length rule, shared by `/proc/sys/kernel/hostname` and
/// `/proc/sys/kernel/domainname`.
///
/// `HOST_NAME_MAX` is the longest name that FITS, not the first one that is
/// too long, so the comparison is `>` and not `>=`. One off here is a name of
/// exactly 64 characters that `sethostname` takes and `/proc` refuses, which
/// shows up as one machine in a fleet quietly keeping its old name.
fn name_fits(value: &str) -> bool {
    value.len() <= crate::uname::HOST_NAME_MAX
}

fn store_hostname(value: &str) -> Result<()> {
    if !name_fits(value) {
        return Err(FsError::InvalidParam);
    }
    crate::uname::set_hostname(value);
    Ok(())
}

fn store_domainname(value: &str) -> Result<()> {
    if !name_fits(value) {
        return Err(FsError::InvalidParam);
    }
    crate::uname::set_domainname(value);
    Ok(())
}

fn proc_kbd_content() -> String {
    super::kbd_layout::proc_content()
}

fn store_kbd(value: &str) -> Result<()> {
    let v = value.trim();
    if v.is_empty() {
        return Ok(());
    }
    if v.eq_ignore_ascii_case("toggle") {
        super::kbd_layout::toggle();
        return Ok(());
    }
    super::kbd_layout::set(v)
}

/// `/proc/self` — target pid is resolved on read, not at `find()` time.
///
/// `/proc/thread-self` is the same link one level down: `<pid>/task/<tid>`,
/// the calling thread's own directory (`proc_thread_self_get_link`).
struct ProcSelfSymINode {
    thread: bool,
}

impl ProcSelfSymINode {
    fn target(&self) -> String {
        let pid = current_process_id().unwrap_or(1);
        if !self.thread {
            return alloc::format!("{}", pid);
        }
        let tid = kernel_hal::thread::get_current_thread()
            .and_then(|t| t.downcast::<Thread>().ok())
            .map_or(pid, |t| t.id());
        alloc::format!("{}/task/{}", pid, tid)
    }
}

impl INode for ProcSelfSymINode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        slice_read_at(self.target().as_bytes(), offset, buf)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        // Its own: 12 is `/proc/cpuinfo`'s, 20 `/proc/net`'s.
        Ok(link_metadata(if self.thread { 28 } else { 19 }, 0))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcFS)
    }
}

#[derive(Clone, Copy)]
enum ProcPidFileKind {
    Stat,
    Cmdline,
    Status,
    Perf,
    Maps,
    Smaps,
    Comm,
    Environ,
    Statm,
    Threads,
    Limits,
    Auxv,
    OomScoreAdj,
    OomAdj,
    OomScore,
    Mounts,
    MountInfo,
    Kmem,
    KmemLimit,
    Io,
    CoredumpFilter,
}

impl ProcPidFileKind {
    /// The file's slot in its process's inode numbers (see `pid_inode`):
    /// one per kind, none of them the directory's 0 or a subdirectory's.
    /// `limits` had 10, which `fd` has, so the two were one file to
    /// anything that compares by inode.
    fn slot(self) -> usize {
        match self {
            Self::Stat => 1,
            Self::Cmdline => 2,
            Self::Status => 3,
            Self::Perf => 4,
            Self::Maps => 5,
            Self::Comm => 6,
            Self::Environ => 7,
            Self::Statm => 8,
            Self::Threads => 9,
            Self::Limits => 12,
            Self::Auxv => 17,
            Self::OomScoreAdj => 18,
            Self::OomAdj => 19,
            Self::OomScore => 20,
            Self::Mounts => 21,
            Self::MountInfo => 22,
            Self::Kmem => 23,
            Self::KmemLimit => 24,
            Self::Io => io::PID_IO_SLOT,
            Self::CoredumpFilter => 41,
            Self::Smaps => 42,
        }
    }

    /// `comm`, `oom_score_adj` and `oom_adj`, the files a write changes.
    fn writable(self) -> bool {
        matches!(
            self,
            Self::Comm | Self::OomScoreAdj | Self::OomAdj | Self::KmemLimit | Self::CoredumpFilter
        )
    }

    /// `maps`, `environ` and `auxv`: `mm_access` guards their OPEN (and so
    /// their read), not their lookup, so `stat` of them works for anybody.
    /// And this tree's own `perf` (per-syscall counts and timings) and
    /// `threads` (what syscall each thread is in, Linux's
    /// `task/<tid>/syscall`, which `ptrace_may_access` guards): both were
    /// readable by anyone, about anyone.
    fn guarded(self) -> bool {
        matches!(
            self,
            Self::Maps | Self::Smaps | Self::Environ | Self::Auxv | Self::Perf | Self::Threads
        )
    }
}

#[cfg(test)]
#[test]
fn perf_and_threads_are_guarded_like_maps() {
    use ProcPidFileKind::*;
    for kind in [Maps, Environ, Auxv, Perf, Threads] {
        assert!(kind.guarded());
    }
    for kind in [Stat, Status, Cmdline, Comm, Statm] {
        assert!(!kind.guarded());
    }
}

/// What `open(2)` of a `/proc/<pid>` file asks beyond its mode: `EACCES` for
/// a guarded one of a process the caller may not read (`proc_mem_open`).
pub fn open_check(inode: &dyn INode) -> crate::error::LxResult {
    match inode.downcast_ref::<ProcPidFileINode>() {
        Some(f) if f.kind.guarded() => match crate::process::find_task(f.pid as _) {
            Some(proc) if !may_read_innards_of(&proc) => Err(crate::error::LxError::EACCES),
            _ => Ok(()),
        },
        _ => Ok(()),
    }
}

/// `/proc/<pid>/maps` in the format of Documentation/filesystems/proc.rst:
/// `address perms offset dev inode pathname`. Consumers (gdb, GC runtimes,
/// address-sanitizer, `pmap`) split on whitespace, so the columns matter more
/// than their exact widths. The backing VMO's koid stands in for the inode and
/// its kernel-object name for the pathname (empty for anonymous memory, like
/// Linux prints anonymous VMAs).
///
/// Built whole on every read, so every allocation in it is asked for
/// fallibly and a process with more mappings than the heap can describe gets
/// ENOMEM, not a kernel panic: both the row count and the name lengths are
/// the process's to choose (see `VmAddressRegion::try_mappings_dump`).
fn proc_pid_maps(proc: &Arc<Process>) -> Result<String> {
    use zircon_object::vm::MMUFlags;
    let mut s = String::new();
    let mm = layout::Mm::of(proc);
    let mut last = None;
    for m in proc.vmar().try_mappings_dump().ok_or(FsError::NoMemory)? {
        let r = if m.flags.contains(MMUFlags::READ) {
            'r'
        } else {
            '-'
        };
        let w = if m.flags.contains(MMUFlags::WRITE) {
            'w'
        } else {
            '-'
        };
        let x = if m.flags.contains(MMUFlags::EXECUTE) {
            'x'
        } else {
            '-'
        };
        let p = if m.shared { 's' } else { 'p' };
        let name = layout::row_name(&m, mm.as_ref());
        let (major, minor, ino) = layout::row_device(proc, name, &mut last);
        // The fixed columns are at most 95 bytes; the name is the rest.
        s.try_reserve(MAPS_ROW_FIXED + name.len())
            .map_err(|_| FsError::NoMemory)?;
        let _ = writeln!(
            s,
            "{:08x}-{:08x} {}{}{}{} {:08x} {:02x}:{:02x} {:<10} {}",
            m.start, m.end, r, w, x, p, m.file_offset, major, minor, ino, name
        );
    }
    Ok(s)
}

/// `/proc/<pid>/smaps`: each `maps` row followed by what `show_smap` says
/// of it, in its order and widths.
///
/// What a page costs is told from its page-table entry: a page with one is
/// resident, all of it this process's own (a fork copies, so no frame of a
/// private mapping has a second mapper here), dirty when the row is
/// anonymous or writable, clean otherwise. `Anonymous` is the resident part
/// of a private mapping of no file; `Locked` the resident part of an
/// `mlock`ed row. `VmFlags` is built from the row's protection, its ceiling
/// (`VM_MAY*`: a shared mapping of a file open read-only is neither `mw`
/// nor `sh`) and the advice recorded for it (`dd`, `lo`).
fn proc_pid_smaps(proc: &Arc<Process>) -> Result<String> {
    use zircon_object::vm::{MMUFlags, PAGE_SIZE};
    let mut s = String::new();
    let mm = layout::Mm::of(proc);
    let mut last = None;
    let vmar = proc.vmar();
    let lp = proc.try_linux();
    for m in vmar.try_mappings_dump().ok_or(FsError::NoMemory)? {
        let flag = |f: MMUFlags, c: char| if m.flags.contains(f) { c } else { '-' };
        let p = if m.shared { 's' } else { 'p' };
        let name = layout::row_name(&m, mm.as_ref());
        let (major, minor, ino) = layout::row_device(proc, name, &mut last);
        s.try_reserve(MAPS_ROW_FIXED + name.len() + SMAPS_ROW_FIXED)
            .map_err(|_| FsError::NoMemory)?;
        let _ = writeln!(
            s,
            "{:08x}-{:08x} {}{}{}{} {:08x} {:02x}:{:02x} {:<10} {}",
            m.start,
            m.end,
            flag(MMUFlags::READ, 'r'),
            flag(MMUFlags::WRITE, 'w'),
            flag(MMUFlags::EXECUTE, 'x'),
            p,
            m.file_offset,
            major,
            minor,
            ino,
            name
        );
        let mapping = vmar.find_mapping(m.start);
        let resident = (m.start..m.end)
            .step_by(PAGE_SIZE)
            .filter(|&a| mapping.as_ref().is_some_and(|x| x.query_vaddr(a).is_ok()))
            .count();
        let kb = |pages: usize| pages * PAGE_SIZE / 1024;
        let file = ino != 0;
        let dirty = !file || m.flags.contains(MMUFlags::WRITE);
        let (clean, dirty) = if dirty { (0, resident) } else { (resident, 0) };
        let anon = if !file && !m.shared { resident } else { 0 };
        let (locked, dontdump) = lp.map_or((false, false), |lp| {
            lp.with_mm_attrs(|a| {
                (
                    a.locked.any_in(m.start, m.end),
                    a.dontdump.any_in(m.start, m.end),
                )
            })
        });
        let size = kb((m.end - m.start) / PAGE_SIZE);
        let rows: [(&str, usize); 19] = [
            ("Size:", size),
            ("KernelPageSize:", 4),
            ("MMUPageSize:", 4),
            ("Rss:", kb(resident)),
            ("Pss:", kb(resident)),
            ("Pss_Dirty:", kb(dirty)),
            ("Shared_Clean:", 0),
            ("Shared_Dirty:", 0),
            ("Private_Clean:", kb(clean)),
            ("Private_Dirty:", kb(dirty)),
            ("Referenced:", kb(resident)),
            ("Anonymous:", kb(anon)),
            ("KSM:", 0),
            ("LazyFree:", 0),
            ("AnonHugePages:", 0),
            ("Shared_Hugetlb:", 0),
            ("Private_Hugetlb:", 0),
            ("Swap:", 0),
            ("SwapPss:", 0),
        ];
        for (key, value) in rows {
            let _ = writeln!(s, "{:<16}{:>8} kB", key, value);
        }
        let _ = writeln!(
            s,
            "{:<16}{:>8} kB",
            "Locked:",
            if locked { kb(resident) } else { 0 }
        );
        let _ = writeln!(s, "THPeligible:    0");
        let may_write = m.ceiling.contains(MMUFlags::WRITE);
        let mut vm_flags = String::new();
        for (on, mnemonic) in [
            (m.flags.contains(MMUFlags::READ), "rd"),
            (m.flags.contains(MMUFlags::WRITE), "wr"),
            (m.flags.contains(MMUFlags::EXECUTE), "ex"),
            (m.shared && may_write, "sh"),
            (m.ceiling.contains(MMUFlags::READ), "mr"),
            (may_write || !m.shared, "mw"),
            (m.ceiling.contains(MMUFlags::EXECUTE), "me"),
            (m.shared, "ms"),
            (name == "[stack]", "gd"),
            (locked, "lo"),
            (!m.shared && m.flags.contains(MMUFlags::WRITE), "ac"),
            (dontdump, "dd"),
        ] {
            if on {
                vm_flags.push_str(mnemonic);
                vm_flags.push(' ');
            }
        }
        let _ = writeln!(s, "VmFlags: {}", vm_flags);
    }
    Ok(s)
}

/// What the lines of one `smaps` entry after its `maps` row take: 21 of
/// at most 32 bytes, and `VmFlags` with every mnemonic.
const SMAPS_ROW_FIXED: usize = 21 * 32 + 64;

/// The most a `maps` row takes besides its name: two 16-digit addresses, the
/// perms, a 16-digit offset, two 8-digit device numbers, a 20-digit inode
/// and the separators and newline.
const MAPS_ROW_FIXED: usize = 16 + 1 + 16 + 1 + 4 + 1 + 16 + 1 + 8 + 1 + 8 + 1 + 20 + 1 + 1;

/// `/proc/<pid>/{stat,cmdline,status}` without snapshotting at lookup time.
struct ProcPidFileINode {
    pid: u64,
    kind: ProcPidFileKind,
}

impl ProcPidFileINode {
    fn bytes(&self) -> Result<Vec<u8>> {
        let proc = crate::process::find_task(self.pid as _).ok_or(FsError::EntryNotFound)?;
        if self.kind.guarded() && !may_read_innards_of(&proc) {
            return Err(FsError::NoPermission);
        }
        Ok(match self.kind {
            ProcPidFileKind::Stat => proc_pid_stat(&proc).into_bytes(),
            ProcPidFileKind::Cmdline => {
                arg_area::read(&proc, false).unwrap_or_else(|| proc_pid_cmdline(&proc))
            }
            ProcPidFileKind::Status => proc_pid_status(&proc).into_bytes(),
            ProcPidFileKind::Perf => match proc.try_linux() {
                Some(lp) => crate::perf::proc_report(lp, self.pid).into_bytes(),
                None => Vec::new(),
            },
            ProcPidFileKind::Maps => proc_pid_maps(&proc)?.into_bytes(),
            ProcPidFileKind::Smaps => proc_pid_smaps(&proc)?.into_bytes(),
            ProcPidFileKind::Comm => alloc::format!("{}\n", proc_comm(&proc)).into_bytes(),
            // NUL-separated KEY=VALUE list, exactly like cmdline's encoding.
            ProcPidFileKind::Environ => arg_area::read(&proc, true).unwrap_or_else(|| {
                let mut out = Vec::new();
                for env in proc
                    .try_linux()
                    .map(|lp| lp.environ())
                    .unwrap_or_default()
                    .iter()
                {
                    out.extend_from_slice(env.as_bytes());
                    out.push(0);
                }
                out
            }),
            ProcPidFileKind::Statm => proc_pid_statm(&proc).into_bytes(),
            ProcPidFileKind::Threads => proc_pid_threads(&proc).into_bytes(),
            ProcPidFileKind::Limits => proc
                .try_linux()
                .map(|lp| limits::proc_pid_limits(lp).into_bytes())
                .unwrap_or_default(),
            ProcPidFileKind::Auxv => arg_area::auxv(&proc),
            ProcPidFileKind::OomScoreAdj => oom::adj_text(&proc).into_bytes(),
            ProcPidFileKind::OomAdj => oom::legacy_text(&proc).into_bytes(),
            ProcPidFileKind::OomScore => oom::score_text(&proc).into_bytes(),
            ProcPidFileKind::Kmem => kmem::text(&proc).into_bytes(),
            ProcPidFileKind::KmemLimit => kmem::limit_text(&proc).into_bytes(),
            ProcPidFileKind::Io => io::process_text(&proc).into_bytes(),
            ProcPidFileKind::CoredumpFilter => format!(
                "{:08x}\n",
                proc.try_linux().map(|lp| lp.coredump_filter()).unwrap_or(0)
            )
            .into_bytes(),
            // One namespace: every process's is the machine's.
            ProcPidFileKind::Mounts => super::proc_mounts_content().into_bytes(),
            ProcPidFileKind::MountInfo => super::mountinfo::content(proc.try_linux()).into_bytes(),
        })
    }
}

/// `proc_coredump_filter_write`: the written text, stripped of white space
/// and of the NUL a C string carries, as `kstrtouint(buf, 0)` reads it --
/// `0x` hexadecimal, a leading `0` octal, decimal otherwise.
fn parse_coredump_filter(buf: &[u8]) -> Option<u32> {
    let text = core::str::from_utf8(buf).ok()?;
    let text = text.trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    let (digits, radix) = if let Some(hex) = text.strip_prefix("0x").or(text.strip_prefix("0X")) {
        (hex, 16)
    } else if text.len() > 1 && text.starts_with('0') {
        (&text[1..], 8)
    } else {
        (text, 10)
    };
    u32::from_str_radix(digits, radix).ok()
}

#[cfg(test)]
#[test]
fn coredump_filter_writes_parse_as_kstrtouint_base_0() {
    assert_eq!(parse_coredump_filter(b"7"), Some(7));
    assert_eq!(parse_coredump_filter(b"7\0"), Some(7));
    assert_eq!(parse_coredump_filter(b"100\n"), Some(100));
    assert_eq!(parse_coredump_filter(b"0x33"), Some(0x33));
    assert_eq!(parse_coredump_filter(b"017"), Some(0o17));
    assert_eq!(parse_coredump_filter(b"0"), Some(0));
    assert_eq!(parse_coredump_filter(b"-1"), None);
    assert_eq!(parse_coredump_filter(b""), None);
}

/// The publication counter of `/proc/<pid>/mounts` and `mountinfo`, for an
/// `EPOLLET` entry on one (`FileLike::readiness_seq`): the count of mount
/// table changes, Linux's `ns->event` that `mounts_poll` is woken by. It
/// moves on a mount, an unmount, a remount, a move and a `pivot_root`.
///
/// `None` for every other inode.
pub(super) fn mount_table_seq(inode: &dyn INode) -> Option<u64> {
    let file = inode.downcast_ref::<ProcPidFileINode>()?;
    match file.kind {
        ProcPidFileKind::Mounts | ProcPidFileKind::MountInfo => Some(super::mount_events()),
        _ => None,
    }
}

impl INode for ProcPidFileINode {
    /// `cmdline` and `environ` are read from the process's memory at
    /// `offset`, as Linux reads them: rebuilding the whole area (a page at a
    /// time) for every `read(2)` made a read in pieces quadratic.
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        if let ProcPidFileKind::Cmdline | ProcPidFileKind::Environ = self.kind {
            let proc = crate::process::find_task(self.pid as _).ok_or(FsError::EntryNotFound)?;
            if self.kind.guarded() && !may_read_innards_of(&proc) {
                return Err(FsError::NoPermission);
            }
            let environ = matches!(self.kind, ProcPidFileKind::Environ);
            if let Some(n) = arg_area::read_at(&proc, environ, offset, buf) {
                return Ok(n);
            }
        }
        slice_read_at(&self.bytes()?, offset, buf)
    }

    /// Every one but `cmdline` and `environ`, which Linux reads from the
    /// process's memory at each offset (`proc_pid_cmdline_read`,
    /// `environ_read`) and seeks as files of size 0.
    fn seq_text(&self) -> Option<Result<Vec<u8>>> {
        match self.kind {
            ProcPidFileKind::Cmdline | ProcPidFileKind::Environ => None,
            _ => Some(self.bytes()),
        }
    }

    /// `comm` renames the process's leader, as `task/<pid>/comm` does;
    /// `oom_score_adj` and `oom_adj` move its OOM adjustment.
    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize> {
        // The rest have no `->write`: `EINVAL` from `vfs_write`.
        if !self.kind.writable() {
            return Err(FsError::InvalidParam);
        }
        let proc = crate::process::find_task(self.pid as _).ok_or(FsError::EntryNotFound)?;
        if matches!(self.kind, ProcPidFileKind::KmemLimit) {
            return kmem::write(&proc, buf);
        }
        if matches!(self.kind, ProcPidFileKind::CoredumpFilter) {
            let value = parse_coredump_filter(buf).ok_or(FsError::InvalidParam)?;
            let lp = proc.try_linux().ok_or(FsError::EntryNotFound)?;
            lp.set_coredump_filter(value);
            return Ok(buf.len());
        }
        if !matches!(self.kind, ProcPidFileKind::Comm) {
            return oom::write(&proc, buf, matches!(self.kind, ProcPidFileKind::OomAdj));
        }
        let leader = proc_first_thread(&proc).ok_or(FsError::EntryNotFound)?;
        write_comm(&proc, &leader, buf)
    }

    /// The `O_TRUNC` of an `fopen(.., "w")` on a file a write changes; see
    /// [`ProcTidCommINode::resize`].
    fn resize(&self, _len: usize) -> Result<()> {
        if self.kind.writable() {
            Ok(())
        } else {
            Err(FsError::NotSupported)
        }
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: self.kind.writable(),
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        let proc = crate::process::find_task(self.pid as _).ok_or(FsError::EntryNotFound)?;
        let mode = match self.kind {
            ProcPidFileKind::Environ | ProcPidFileKind::Auxv => 0o400,
            kind if kind.writable() => 0o644,
            _ => 0o444,
        };
        let metadata = file_metadata(pid_inode(self.pid, self.kind.slot()), mode);
        Ok(owner::of(&proc, metadata))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcFS)
    }
}

fn proc_net_tcp_content() -> String {
    crate::net::proc_net_tcp_content()
}

fn proc_net_udp_content() -> String {
    crate::net::proc_net_udp_content()
}

fn proc_net_tcp6_content() -> String {
    crate::net::proc_net_tcp6_content()
}

fn proc_net_udp6_content() -> String {
    crate::net::proc_net_udp6_content()
}

fn proc_net_unix_content() -> String {
    crate::net::proc_net_unix_content()
}

fn proc_net_dev_content() -> String {
    // Linux-like procfs content used by BusyBox `ifconfig`.
    let mut s = String::new();
    let _ = writeln!(
        s,
        "Inter-|   Receive                                                |  Transmit"
    );
    let _ = writeln!(
        s,
        " face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed"
    );

    let ifaces = kernel_hal::net::get_net_device();
    if ifaces.is_empty() {
        let _ = writeln!(s, "{:>6}: 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0", "lo");
        return s;
    }

    for iface in ifaces.iter() {
        let name = iface.get_ifname();
        let stats = iface.get_stats();
        let _ = writeln!(
            s,
            "{:>6}: {:>7} {:>7} {:>4} {:>4}    0     0          0         0 {:>8} {:>8} {:>4} {:>4}    0     0       0          0",
            name,
            stats.rx_bytes,
            stats.rx_packets,
            stats.rx_errors,
            stats.rx_dropped,
            stats.tx_bytes,
            stats.tx_packets,
            stats.tx_errors,
            stats.tx_dropped,
        );
    }
    s
}

/// One row of `/proc/net/route`, the table `route -n` and `netstat -r` print
/// and every "what is my default gateway" check parses.
///
/// Three things in it are load-bearing. The addresses are the kernel's own
/// byte order, printed as EIGHT hex digits: `route` reads fixed-width fields,
/// and a default route printed as `0` instead of `00000000` shifts every
/// column after it. The flags are a bitmask, and `RTF_GATEWAY` (0x2) on top of
/// `RTF_UP` (0x1) is what marks the row as the one to send off-link traffic
/// to. And the mask is derived from the prefix length, so a `/24` that prints
/// a `/32` mask makes the machine believe it has no neighbours.
///
/// It takes its four values as arguments because the rows come from
/// `drivers::all_net()`, which is empty in every host test: with the loop
/// reading the interfaces, nothing in the row is reachable.
fn route_row(name: &str, dst: u32, gateway: u32, prefix_len: u8) -> String {
    let mask = u32::from_ne_bytes(crate::net::ipv4_netmask(prefix_len).0);
    let flags = if gateway != 0 {
        0x0003 // RTF_UP | RTF_GATEWAY
    } else {
        0x0001 // RTF_UP
    };
    alloc::format!("{name}\t{dst:08X}\t{gateway:08X}\t{flags:04X}\t0\t0\t0\t{mask:08X}\t0\t0\t0\n")
}

fn proc_net_route_content() -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT"
    );

    let ifaces = drivers::all_net().as_vec();
    for iface in ifaces.iter() {
        let name = iface.get_ifname();
        for route in iface.get_routes() {
            if let IpCidr::Ipv4(dst_cidr) = route.dst {
                let dst = u32::from_ne_bytes(dst_cidr.address().0);
                let gateway = match route.gateway {
                    Some(IpAddress::Ipv4(gw)) => u32::from_ne_bytes(gw.0),
                    _ => 0,
                };
                s.push_str(&route_row(&name, dst, gateway, dst_cidr.prefix_len()));
            }
        }
    }
    s
}

fn proc_uptime_content() -> String {
    // Format: "<uptime_seconds> <idle_seconds>\n". `idle_seconds` is the
    // idle column of `/proc/stat` summed over the CPUs, as Linux sums it
    // (`kstats::idle_ns_total`): the halts plus the time no task claimed.
    let now = kernel_hal::timer::timer_now().as_nanos() as u64;
    uptime_text(now, kernel_hal::kstats::idle_ns_total(now))
}

/// `/proc/uptime` from its two inputs: nanoseconds up, and nanoseconds
/// halted summed over every CPU.
///
/// As `uptime_proc_show` prints it: the idle time is the SUM over the CPUs
/// (`for_each_possible_cpu`), so on a machine with more than one CPU it can
/// exceed the uptime, and both numbers are `%lu.%02lu` -- hundredths
/// truncated, never rounded. It used to divide the idle sum by the CPU
/// count and round, which no Linux reader expects.
fn uptime_text(uptime_ns: u64, idle_ns: u64) -> String {
    let two = |ns: u64| {
        format!(
            "{}.{:02}",
            ns / 1_000_000_000,
            ns % 1_000_000_000 / 10_000_000
        )
    };
    format!("{} {}\n", two(uptime_ns), two(idle_ns))
}

/// `/proc/stat` — aggregate and per-CPU counters in USER_HZ jiffies
/// (BusyBox `top` reads this after chdir to `/proc` and diffs consecutive
/// reads to compute %usr/%sys/%idle). `user`/`system` come from real CPU time
/// measured around each thread's `Future::poll` call — never wall-clock time
/// spent blocked in a syscall — and `idle` from the same halt-time counter
/// `/proc/perf/kernel` and `/proc/uptime` already use, so all three views
/// agree with each other and with reality.
///
/// `btime` is the boot time in seconds since the epoch, `intr` the interrupts
/// handled since boot, `processes` the processes created since boot
/// (`total_forks`) and `ctxt` the context switches. All four read 0
/// (`processes` read the number ALIVE): `ps -o lstart` adds the process's start
/// ticks to `btime`, so every process started on 1 January 1970, and `vmstat`
/// differentiated `processes`, `intr` and `ctxt` into forks, interrupts and
/// switches per second, all 0 or negative.
///
/// `procs_blocked` is still 0: it is `nr_iowait()`, and nothing here tracks a
/// process as blocked on I/O as opposed to sleeping, so there is no number to
/// report rather than a number being withheld.
fn proc_stat_content() -> String {
    let running = crate::loadavg::runnable_count();
    let btime = boot_time_secs(
        kernel_hal::timer::timer_now_realtime(),
        kernel_hal::timer::timer_now(),
    );
    let intr = kernel_hal::kstats::snapshot().irq_total;
    let forks = crate::process::processes_created();
    // `ctxt` is `nr_context_switches()`, and `vmstat` differentiates it into
    // its `cs` column: a hard 0 made that column read 0 switches per second
    // for ever, which is the one number that says whether a machine is
    // thrashing. Here the scheduler is cooperative, so the switch IS the poll:
    // handing a CPU to a task is counted once per hand-over
    // (`kstats::sched_stats().0`). On libos there is no scheduler of ours and
    // it stays 0, as it was everywhere before.
    let ctxt = kernel_hal::kstats::sched_stats().0;

    // One line per ONLINE cpu, keyed by that cpu's own logical id — not by a
    // position in `0..count`. The two differ exactly when SMP bring-up is
    // partial: `online_cpu_count` is the POPCOUNT of the online bitmask, so a
    // machine that brought up CPUs 0, 1 and 3 printed `cpu0 cpu1 cpu2`, and
    // `cpu2`'s row carried CPU 2's counters — a core that never ran, i.e. an
    // all-idle row — while CPU 3's real time appeared nowhere. `mpstat -P ALL`
    // and every per-core meter then showed one core missing and one core
    // permanently idle, which is precisely the picture of a machine "running on
    // fewer cores than it has".
    let online = kernel_hal::cpu_online_mask();
    let times: Vec<(usize, (u64, u64, u64))> = (0..64)
        .filter(|cpu| online & (1u64 << cpu) != 0)
        .map(|cpu| (cpu, kernel_hal::kstats::cpu_times_jiffies(cpu)))
        .collect();
    let cpu_lines = cpu_times_text(&times);

    format!(
        "{cpu_lines}\
         intr {intr}\n\
         ctxt {ctxt}\n\
         btime {btime}\n\
         processes {forks}\n\
         procs_running {}\n\
         procs_blocked 0\n\
         softirq 0 0 0 0 0 0 0 0 0 0 0\n",
        running
    )
}

/// The CPU lines of `/proc/stat`: the `cpu` summary, then one line per CPU,
/// from each CPU's `(user, system, idle)` jiffies.
///
/// For its readers the file IS the column order -- `top`, `vmstat`, `mpstat`
/// and every container runtime index into the line by position -- so system
/// time landing in the idle column makes a saturated machine read as an idle
/// one. The times are an argument because `kstats::cpu_times_jiffies` counts a
/// scheduler this build does not run: on the host every column is 0, and two
/// columns can be swapped, or the sum taken over the wrong one, without a
/// single test changing its answer.
fn cpu_times_text(times: &[(usize, (u64, u64, u64))]) -> String {
    let (mut total_user, mut total_sys, mut total_idle) = (0u64, 0u64, 0u64);
    let mut per_cpu = String::new();
    for &(cpu, (user, sys, idle)) in times.iter() {
        total_user += user;
        total_sys += sys;
        total_idle += idle;
        // "cpuN user nice system idle iowait irq softirq steal guest guest_nice"
        let _ = writeln!(per_cpu, "cpu{cpu} {user} 0 {sys} {idle} 0 0 0 0 0 0");
    }
    format!("cpu  {total_user} 0 {total_sys} {total_idle} 0 0 0 0 0 0\n{per_cpu}")
}

/// The `btime` of `/proc/stat`: when the machine booted, in seconds since
/// the epoch, which is the wall clock now minus how long it has been up
/// (`getboottime64`). `ps` adds a process's start ticks to it to print
/// `lstart`/`start_time`, so a `btime` of 0 dates every process to 1970.
/// A wall clock behind the uptime (unset RTC) gives 0 rather than a wrap.
fn boot_time_secs(realtime: Duration, monotonic: Duration) -> u64 {
    realtime.saturating_sub(monotonic).as_secs()
}

/// `/proc/loadavg` — one-line load averages for `top` header.
fn proc_loadavg_content() -> String {
    let procs = all_processes();
    // Runnable count (excludes idle/blocked tasks), not the live-task count —
    // see `loadavg::runnable_count`. The denominator is Linux's `nr_threads`
    // and the two floors are `loadavg::loadavg_tasks`; a denominator of live
    // PROCESSES came out below the numerator.
    let (running, total) = crate::loadavg::loadavg_tasks(
        crate::loadavg::runnable_count(),
        crate::loadavg::count_threads(),
    );
    // `idr_get_cursor() - 1`: the last pid HANDED OUT. This was the last
    // process the job-tree walk reached, which is an order the tree decides
    // and not an order in time, so a shell's own pid was printed as the
    // newest long after it had forked. KoIDs are handed out in increasing
    // order, so the largest live one is the newest.
    // In a PID namespace it is the reader's namespace's own last number
    // (kselftest proc-loadavg-001), reaped or not.
    let last_pid = current_process()
        .and_then(|p| p.try_linux().and_then(|lp| lp.pid_ns().last_number()))
        .map(u64::from)
        .unwrap_or_else(|| procs.iter().map(|p| p.id()).max().unwrap_or(1));
    loadavg_text(crate::loadavg::loadavg_f64(), running, total, last_pid)
}

/// The one line of `/proc/loadavg`.
///
/// The fourth field is `runnable/total`, in that order and with that
/// separator: `uptime`, `procps` and every monitoring agent read the half
/// before the slash as the run queue. Swapped, an idle machine with many
/// threads reports a run queue of hundreds, which is what a pager fires on.
fn loadavg_text(load: [f64; 3], running: usize, total: usize, last_pid: u64) -> String {
    let [l1, l5, l15] = load;
    format!("{l1:.2} {l5:.2} {l15:.2} {running}/{total} {last_pid}\n")
}

fn proc_meminfo_content() -> String {
    let (used, total) = kernel_hal::mem::memory_usage();
    let (kheap_used, kheap_total) = kernel_hal::mem::kernel_heap_usage();
    // What the caches would give back if asked: unmapped page-cache files and
    // ELF images nobody runs any more. The frames behind them are inside
    // `used`, and they stay there after the program that read them exits --
    // which is the point of a cache, and which `free` showed as memory the
    // program never returned.
    let cached = kernel_hal::shrinker::reclaimable()
        .saturating_add(kernel_hal::shrinker::deferred_reclaimable_recent());
    let reserve = kernel_hal::mem::memory_reserve();
    meminfo_text(used, total, kheap_used, kheap_total, cached, reserve)
}

/// The text of `/proc/meminfo` for a given set of counters.
///
/// The counters are arguments because `mem::memory_usage()` and
/// `mem::kernel_heap_usage()` both answer `(0, 0)` on the host: with them read
/// inside, every number in the file is zero, the kernel-heap block never
/// appears, and `free = total - used` cannot be told apart from
/// `used - total`. This is the file `free(1)`, every task manager and every
/// runtime that sizes a cache read, and bytes printed where kilobytes are
/// expected are a machine that claims a thousand times the memory it has.
///
/// `cached` is what the reclaimable caches hold. It is part of `used` -- those
/// are allocated frames -- and is reported the way Linux does: as `Cached:`,
/// and inside `MemAvailable:`, since a cache gives it back under pressure.
/// `free(1)` and `htop` subtract `Cached:` from used memory; with it at zero,
/// every file a closed program had read stayed on the "used" bar.
///
/// `reserve` is the part of the free RAM the kernel keeps for itself (the
/// frame reserve): user allocations are refused once free RAM falls to it,
/// so it is `MemFree:` but never `MemAvailable:` -- Linux subtracts
/// `totalreserve_pages` for the same reason. Counted in, a program sizing
/// itself by `MemAvailable` was promised 16-64 MiB it could only reach
/// through the OOM killer.
fn meminfo_text(
    used: usize,
    total: usize,
    kheap_used: usize,
    kheap_total: usize,
    cached: usize,
    reserve: usize,
) -> String {
    let free = total.saturating_sub(used);
    // Never more than is used: two caches can hold the same frames (an ELF
    // image borrowing the page cache), and a cache cannot free what is free.
    let cached = cached.min(used);
    let available = free
        .saturating_sub(reserve)
        .saturating_add(cached)
        .min(total);
    let mut s = String::with_capacity(128);
    let _ = writeln!(s, "MemTotal:     {:>10} kB", total / 1024);
    let _ = writeln!(s, "MemFree:      {:>10} kB", free / 1024);
    let _ = writeln!(s, "MemAvailable: {:>10} kB", available / 1024);
    let _ = writeln!(s, "Buffers:               0 kB");
    let _ = writeln!(s, "Cached:       {:>10} kB", cached / 1024);
    // No swap device exists (`/proc/swaps` lists none), so these three are
    // true zeros; `free(1)` and `vmstat` read the swap line from them.
    let _ = writeln!(s, "SwapCached:            0 kB");
    let _ = writeln!(s, "SwapTotal:             0 kB");
    let _ = writeln!(s, "SwapFree:              0 kB");
    // The kernel heap is a FIXED arena, separate from the frames above, and
    // running it out kills the machine (`alloc_error` -> panic). It appeared
    // in no /proc file, so its growth could only be seen as the crash. Not a
    // Linux meminfo field name: KernelHeap* says what it is.
    if kheap_total > 0 {
        let _ = writeln!(s, "KernelHeapTotal: {:>10} kB", kheap_total / 1024);
        let _ = writeln!(s, "KernelHeapUsed:  {:>10} kB", kheap_used / 1024);
        let _ = writeln!(
            s,
            "KernelHeapFree:  {:>10} kB",
            kheap_total.saturating_sub(kheap_used) / 1024
        );
    }
    s
}

/// `/proc/kheap` — where the kernel heap went, live, by size class.
///
/// The counterpart of `/proc/memhogs` for the fixed kernel arena. Read it
/// twice while the desktop runs: the size class that grew between the reads is
/// the leak, and seeing that beats reading it off the OOM panic afterwards.
fn proc_kheap_content() -> String {
    kernel_hal::mem::kernel_heap_report()
}

/// `/proc/memhogs` — where the physical RAM actually went.
///
/// `frame_alloc FAILED: 2561 MiB used / 2561 MiB managed` says memory is gone
/// but not to whom, and the two possible answers need opposite fixes: if the
/// live processes account for it, the desktop simply does not fit; if they do
/// not, the kernel is leaking and no amount of trimming userspace will help.
///
/// So this reports both sides and, most importantly, the DIFFERENCE:
///
///   * per-process private/shared/mapped bytes (the `/proc/<pid>/status`
///     numbers), biggest first,
///   * the MAP_SHARED file-VMO registry, which holds committed pages that
///     belong to NO process once the last mapper exits,
///   * `unattributed` = used - (private + shared + registry). Anything large
///     there is kernel-side: ramfs file contents, the kernel heap, or frames
///     that were allocated and never freed.
///
/// Read it while the desktop is up, not only after the failure: the shape of
/// the growth over two reads is what distinguishes a leak from a working set.
///
/// Deliberately NOT printed from the `frame_alloc` failure path: that runs
/// inside page-fault handling with the faulting VMAR's lock held, and walking
/// every process takes those same locks — the report would deadlock exactly
/// when it is needed.
/// `/proc/syscalls`: how many times each syscall has been made since boot,
/// busiest first. Numbers are the raw x86_64 ones (`asm/unistd_64.h`); read
/// this twice around a suspicious interval and subtract to get a profile of
/// what a process is actually doing when it burns system time in silence.
fn proc_syscalls_content() -> alloc::string::String {
    use core::fmt::Write;
    let mut out = alloc::string::String::from("# syscall calls (x86_64 numbers, busiest first)\n");
    for (num, calls) in crate::syscall_stats::snapshot() {
        let _ = writeln!(out, "{:>4} {}", num, calls);
    }
    // Each process's last call. With every process asleep this names the
    // syscall each one went to sleep in -- the thing a histogram cannot say
    // and a log will never print. Not ordered: ordering it cost one
    // machine-wide atomic increment per syscall and hid the quiet processes
    // behind the busy one (see `syscall_stats::TRACE`).
    out.push_str("# last call per process: pid/syscall\n");
    let mut line = alloc::string::String::new();
    for (i, (pid, num)) in crate::syscall_stats::trace().into_iter().enumerate() {
        let _ = write!(line, "{}/{} ", pid, num);
        if i % 12 == 11 {
            let _ = writeln!(out, "{}", line.trim_end());
            line.clear();
        }
    }
    if !line.is_empty() {
        let _ = writeln!(out, "{}", line.trim_end());
    }
    out
}

fn proc_memhogs_content() -> String {
    let (used, total) = kernel_hal::mem::memory_usage();
    let procs = crate::process::all_live_processes();
    let mut rows: Vec<(u64, u64, u64, zircon_object::object::KoID, String)> = procs
        .iter()
        .map(|p| {
            let st = p.vmar().get_task_stats();
            (
                st.private_bytes(),
                st.shared_bytes(),
                st.mapped_bytes(),
                p.id(),
                p.name(),
            )
        })
        .collect();
    rows.sort_by_key(|r| core::cmp::Reverse(r.0));

    let sum_priv: u64 = rows.iter().map(|r| r.0).sum();
    let sum_shared: u64 = rows.iter().map(|r| r.1).sum();
    let (reg_entries, reg_bytes) = super::file::shared_file_vmo_stats();

    let mib = |b: u64| b / (1024 * 1024);
    let mut s = String::with_capacity(2048);
    let _ = writeln!(
        s,
        "physical:   {:>6} MiB used / {:>6} MiB managed",
        mib(used as u64),
        mib(total as u64)
    );
    let _ = writeln!(
        s,
        "processes:  {} live, {} MiB private, {} MiB shared",
        rows.len(),
        mib(sum_priv),
        mib(sum_shared)
    );
    let _ = writeln!(
        s,
        "shared-vmo registry: {} entries, {} MiB committed (owned by no process)",
        reg_entries,
        mib(reg_bytes)
    );
    // Per-kind VMO accounting. When the per-process totals do not add up to
    // physical use, this says WHICH kind of object holds the rest, and the
    // answers need opposite fixes: a growing `Contiguous` count is the DRM
    // buffer pool, a growing `PagedSource` count is orphaned file mappings, a
    // growing `Paged` count with no process behind it is a plain VMO leak.
    let _ = writeln!(s, "vmo by kind (live / declared MiB):");
    for (kind, live, bytes) in zircon_object::vm::vmo_stats() {
        let _ = writeln!(
            s,
            "  {:<12} {:>6} / {:>6}",
            alloc::format!("{:?}", kind),
            live,
            mib(bytes as u64)
        );
    }
    let (_, sole, inode_lo, inode_hi) = super::file::shared_file_vmo_refs();
    let _ = writeln!(
        s,
        "shared-vmo refs: {} entries with no mapper left, inode strong refs {}..{}",
        sole, inode_lo, inode_hi
    );
    let attributed = sum_priv
        .saturating_add(sum_shared)
        .saturating_add(reg_bytes);
    let _ = writeln!(
        s,
        "unattributed: {} MiB (kernel heap, ramfs contents, or leaked frames)",
        mib((used as u64).saturating_sub(attributed))
    );
    let _ = writeln!(s);
    let _ = writeln!(s, "     PID    PRIV_KB  SHARED_KB  MAPPED_KB  NAME");
    for (priv_b, shared_b, mapped_b, pid, name) in rows.iter().take(40) {
        let _ = writeln!(
            s,
            "{:>8} {:>10} {:>10} {:>10}  {}",
            pid,
            priv_b / 1024,
            shared_b / 1024,
            mapped_b / 1024,
            name
        );
    }
    s
}

/// Minimal `/proc/cpuinfo` for fastfetch CPU detection on x86_64.
/// `/proc/oops` — the contained-fault record kept in RAM by `kernel_hal::oops_log`.
///
/// The fault path cannot write a file (interrupts off, heap possibly smashed,
/// no locks may be taken), so it appends here instead and userspace persists it
/// to `/var/log/oops.log`. Empty output means no kernel fault has been contained
/// since boot — the healthy case.
fn proc_oops_content() -> String {
    let bytes = kernel_hal::oops_log::snapshot();
    if bytes.is_empty() {
        return String::from("# no contained kernel faults since boot\n");
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

// A block of its own, not a line in the one above: `lazy_static!` expands
// recursively, one level per entry, and that block is already at the macro
// recursion limit -- one more entry in it fails to compile.
lazy_static! {
    static ref PROC_UDRIVERS: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 165,
        generate: proc_udrivers_content,
    });
    /// `/proc/udevices`: the same, with where each device sits.
    static ref PROC_UDEVICES: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 168,
        generate: proc_udevices_content,
    });
    /// `/proc/hung`: the servers the kernel killed for hanging.
    static ref PROC_HUNG: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 167,
        generate: crate::process::hung_text,
    });
    static ref PROC_SWITCH_ROOT: Arc<dyn INode> = Arc::new(ProcSysWritableINode {
        inode: 166,
        generate: super::late_root::proc_content,
        store: |dev| super::late_root::proc_store(dev, current_process_id()),
    });
}

lazy_static! {
    /// `/proc/stalls` — the blocking waits outstanding RIGHT NOW, longest
    /// first. Every other wait counter in the kernel is recorded when the wait
    /// ends, so the one case that matters -- a wait that never ends, which is
    /// what a frozen window is -- appears in none of them. See
    /// `crate::sync::stall`.
    static ref PROC_STALLS: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 144,
        generate: proc_stalls_content,
    });
}

/// `/proc/stalls`: see [`crate::sync::stall`].
fn proc_stalls_content() -> String {
    crate::sync::stall::render()
}

fn proc_gpudbg_content() -> String {
    // GPUs register as DRM devices (Device::Drm), not displays, and there may be
    // more than one — dump every one.
    let mut s = String::new();
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.debug_dump());
    }
    if s.is_empty() {
        s.push_str("[gpudbg] no DRM driver with debug support\n");
    }
    s.push_str(&crate::fs::devfs::drm_scheme::exec_sched::stats_line());
    s.push('\n');
    s
}

/// `/proc/gpustep5` — opt-in: the real vendored RM core's own attach path
/// (real HAL bind/attach work). Moved out of `/proc/gpudbg` after it hung
/// real hardware on a plain `cat` -- deliberately separate so `gpudbg`
/// stays safe to poll.
fn proc_gpustep5_content() -> String {
    // TEMPORARY: bracket the generic driver-enumeration dispatch itself,
    // to isolate whether a real-hardware hang is inside NvidiaGpu's own
    // bringup_step5 or already stuck in all_drm()/the per-driver loop
    // before it -- two prior real-hardware tests (confirmed-fresh
    // binaries) showed zero trace output even from bringup_step5's own
    // first line, so this checkpoint runs strictly before that call.
    log::warn!("[gpustep5] proc_gpustep5_content: entered, about to enumerate drm drivers");
    let drivers = kernel_hal::drivers::all_drm();
    log::warn!(
        "[gpustep5] proc_gpustep5_content: got driver list, count={}",
        drivers.as_vec().len()
    );
    let mut s = String::new();
    for d in drivers.as_vec().iter() {
        log::warn!("[gpustep5] proc_gpustep5_content: calling bringup_step5 on next driver");
        s.push_str(&d.bringup_step5());
        log::warn!("[gpustep5] proc_gpustep5_content: bringup_step5 returned");
    }
    if s.is_empty() {
        s.push_str("[gpustep5] no DRM driver with bring-up support\n");
    }
    s
}

/// `/proc/gpustep6` — opt-in: real `kgspInitRm` GSP-RM boot. Requires
/// `/proc/gpustep5` to have succeeded first. The deepest, riskiest bring-up
/// step yet (VBIOS/FWSEC extraction, Booter secure boot, WPR2 setup).
fn proc_gpustep6_content() -> String {
    let mut s = String::new();
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.bringup_step6());
    }
    if s.is_empty() {
        s.push_str("[gpustep6] no DRM driver with bring-up support\n");
    }
    s
}

/// `/proc/gpustep7` â readback of the firmware-provided GspStaticConfigInfo
/// (GPU name, VRAM geometry, VBIOS IDs) fetched from the live GSP-RM during
/// `/proc/gpustep6`. Pure readback: safe to cat repeatedly.
fn proc_gpustep7_content() -> String {
    let mut s = String::new();
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.bringup_step7());
    }
    if s.is_empty() {
        s.push_str("[gpustep7] no DRM driver with bring-up support\n");
    }
    s
}

/// `/proc/gpustep8` â RM API controls served by the live GSP-RM (name,
/// UUID, FB heap total/free). Read-only; safe to cat repeatedly.
fn proc_gpustep8_content() -> String {
    let mut s = String::new();
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.bringup_step8());
    }
    if s.is_empty() {
        s.push_str("[gpustep8] no DRM driver with bring-up support\n");
    }
    s
}

/// `/proc/gpustep9` â gpuStatePreInit/StateInit/StateLoad (rest of the real
/// RmInitAdapter) against the live GSP. One-shot per boot; result cached.
fn proc_gpustep9_content() -> String {
    let mut s = String::new();
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.bringup_step9());
    }
    if s.is_empty() {
        s.push_str("[gpustep9] no DRM driver with bring-up support\n");
    }
    s
}

/// `/proc/gpustep10` — first real copy-engine data movement (CE memset +
/// copy between VRAM buffers, CPU readback verify). Cached per boot.
fn proc_gpustep10_content() -> String {
    let mut s = String::new();
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.bringup_step10());
    }
    if s.is_empty() {
        s.push_str("[gpustep10] no DRM driver with bring-up support\n");
    }
    s
}

/// `/proc/gpuready` — is the console GPU usable by a GL/Vulkan client yet?
///
/// READ-ONLY, unlike every `/proc/gpustep*` beside it: those perform their
/// step when read, and this one is polled in a loop by a boot that is waiting
/// on it. First line is the verdict, on its own, so a shell can decide with
/// one read:
///
/// ```text
/// gpuready: waiting
/// 17:00.0 GeForce RTX 2060 Super: rm=yes gr=no
/// ```
///
/// `ready` when every console GPU is RM-attached with its GR ladder built,
/// `waiting` while any of them is not there yet, and `none` when no driver
/// has a console GPU to wait for (QEMU, virtio, a box with no NVIDIA card) --
/// which a waiter must read as "stop waiting", never as "not yet".
///
/// It exists because the console GPU comes up in the MIDDLE of a live
/// session and nothing told userspace when. See `console_gpu_ready`.
fn proc_gpuready_content() -> String {
    // A read is the signal the deferred bring-up actually wanted: init has got
    // as far as starting a GPU session. See `drm::gpu_ready_was_read`.
    crate::fs::devfs::drm::note_gpu_ready_read();
    use crate::fs::devfs::served::card;
    let left = card::left_to_udrv_nvidia();
    gpuready_report(
        crate::fs::devfs::drm::console_bringup_expected() || left > 0,
        kernel_hal::drivers::all_drm()
            .as_vec()
            .iter()
            .filter_map(|d| d.console_gpu_ready())
            .chain(card::gpuready_lines(left)),
    )
}

/// The verdict and the detail, from whatever the drivers answered. Split out
/// from the `/proc` read so the decision can be tested without a GPU: the one
/// that matters is `none` vs `waiting`, because a waiter that confuses them
/// either stalls a boot that has nothing to wait for, or gives up on a card
/// that is seconds from being ready.
fn gpuready_report(
    bringup_expected: bool,
    entries: impl Iterator<Item = (bool, String)>,
) -> String {
    // Nothing is going to bring the console GPU up this boot -- a single-GPU
    // box without `nvidia.console_gpu`, or any box booted with
    // `nvidia.noconsole_gpu`. The card is present and will answer `rm=no`
    // forever, so reporting what it answers would promise a readiness nobody
    // scheduled, and a waiter would sit out its whole timeout before starting
    // the session. `none` is the honest answer and means "start now".
    if !bringup_expected {
        return String::from("gpuready: none\nno console-GPU bring-up is scheduled this boot\n");
    }
    let mut detail = String::new();
    let mut seen = false;
    let mut ready = true;
    for (ok, line) in entries {
        seen = true;
        ready &= ok;
        detail.push_str(&line);
        detail.push('\n');
    }
    let verdict = if !seen {
        "none"
    } else if ready {
        "ready"
    } else {
        "waiting"
    };
    alloc::format!("gpuready: {}\n{}", verdict, detail)
}

/// `/proc/gpustep14` — CONSOLE GPU full bring-up chained in one shot (attach ->
/// GSP boot with console SEC2 drain -> RM controls -> state-load -> CE),
/// bringing the primary to the same state as the secondary. Capture with
/// `cat /proc/gpustep14 > /r14.txt; sync`.
fn proc_gpustep14_content() -> String {
    let mut s = String::new();
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.bringup_step14());
    }
    if s.is_empty() {
        s.push_str("[gpustep14] no DRM driver with bring-up support\n");
    }
    s
}

/// `/proc/gpustep15` — GR (graphics/compute) engine GPC/TPC/SM config probe on
/// a state-loaded GPU, via the live GSP-RM. Read-only, repeatable.
fn proc_gpustep15_content() -> String {
    let mut s = String::new();
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.bringup_step15());
    }
    if s.is_empty() {
        s.push_str("[gpustep15] no DRM driver with bring-up support\n");
    }
    s
}

/// `/proc/gpustep16` — GR allocation ladder (client/device/subdevice/VAS/
/// TSG(GR)/ctxshare) on a state-loaded GPU via the vendored resource server.
/// Idempotent (the ladder stays alive for step17).
fn proc_gpustep16_content() -> String {
    let mut s = String::new();
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.bringup_step16());
    }
    if s.is_empty() {
        s.push_str("[gpustep16] no DRM driver with bring-up support\n");
    }
    s
}

/// `/proc/gpustep17` — compute channel on the step-16 ladder (USERD + GPFIFO
/// memory + channel-in-TSG + TURING_COMPUTE_A + schedule). Idempotent.
fn proc_gpustep17_content() -> String {
    let mut s = String::new();
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.bringup_step17());
    }
    if s.is_empty() {
        s.push_str("[gpustep17] no DRM driver with bring-up support\n");
    }
    s
}

/// `/proc/gpustep18` — first Eclipse-authored submission on the step-17
/// channel (semaphore method stream + GP entry + GPPut + doorbell + CPU
/// poll). Idempotent once fully successful.
fn proc_gpustep18_content() -> String {
    let mut s = String::new();
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.bringup_step18());
    }
    if s.is_empty() {
        s.push_str("[gpustep18] no DRM driver with bring-up support\n");
    }
    s
}

/// `/proc/gpustep19` — first real compute launch (Turing QMD + minimal SM75
/// kernel via SEND_PCAS, verified by the QMD RELEASE0 semaphore). Idempotent
/// once the semaphore lands.
fn proc_gpustep19_content() -> String {
    let mut s = String::new();
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.bringup_step19());
    }
    if s.is_empty() {
        s.push_str("[gpustep19] no DRM driver with bring-up support\n");
    }
    s
}

/// `/proc/gpustep20` — kernel store: patched-immediate MOV+STG+EXIT on the
/// step-19 harness with triple verification. Idempotent once verified.
fn proc_gpustep20_content() -> String {
    let mut s = String::new();
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.bringup_step20());
    }
    if s.is_empty() {
        s.push_str("[gpustep20] no DRM driver with bring-up support\n");
    }
    s
}

/// `/proc/gpustep21` — 32-thread kernel with per-thread verification.
fn proc_gpustep21_content() -> String {
    let mut s = String::new();
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.bringup_step21());
    }
    if s.is_empty() {
        s.push_str("[gpustep21] no DRM driver with bring-up support\n");
    }
    s
}

/// `/proc/gpustep22` — chip-scale grid (68 CTAs / 2176 threads), verified.
fn proc_gpustep22_content() -> String {
    let mut s = String::new();
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.bringup_step22());
    }
    if s.is_empty() {
        s.push_str("[gpustep22] no DRM driver with bring-up support\n");
    }
    s
}

/// `/proc/gpustep23` — integer SAXPY (load-compute-store), per-element verified.
fn proc_gpustep23_content() -> String {
    let mut s = String::new();
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.bringup_step23());
    }
    if s.is_empty() {
        s.push_str("[gpustep23] no DRM driver with bring-up support\n");
    }
    s
}

/// `/proc/gpuinit` — the whole compute bring-up ladder in one cat:
/// core RM attach (5) → GSP-RM boot (6) → state load (9) → GR alloc
/// ladder (16) → GPFIFO channel (17). Each internal step is idempotent
/// (guarded by its own done-flag), so re-catting is safe and a stage that
/// already ran is a fast no-op. After this, /proc/gpustep23 (or the
/// benchmark) can launch compute directly.
fn proc_gpuinit_content() -> String {
    let mut s = String::new();
    let drivers = kernel_hal::drivers::all_drm();
    if drivers.as_vec().is_empty() {
        return String::from("[gpuinit] no DRM driver with bring-up support\n");
    }
    for d in drivers.as_vec().iter() {
        s.push_str("[gpuinit] ===== stage 1/5: RM core attach (step5) =====\n");
        s.push_str(&d.bringup_step5());
        s.push_str("[gpuinit] ===== stage 2/5: GSP-RM boot (step6) =====\n");
        s.push_str(&d.bringup_step6());
        s.push_str("[gpuinit] ===== stage 3/5: state pre-init/init/load (step9) =====\n");
        s.push_str(&d.bringup_step9());
        s.push_str("[gpuinit] ===== stage 4/5: GR alloc ladder (step16) =====\n");
        s.push_str(&d.bringup_step16());
        s.push_str("[gpuinit] ===== stage 5/5: GPFIFO + TURING_COMPUTE_A channel (step17) =====\n");
        s.push_str(&d.bringup_step17());
    }
    s.push_str(
        "[gpuinit] ===== chain complete -- GPU ready; cat /proc/gpustep23 to run SAXPY =====\n",
    );
    s
}

/// `/proc/gpubench` — integer-ALU GIOPS benchmark (needs /proc/gpuinit first).
fn proc_gpubench_content() -> String {
    let mut s = String::new();
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.bringup_bench());
    }
    if s.is_empty() {
        s.push_str("[gpubench] no DRM driver with bench support\n");
    }
    s
}

/// `/proc/gpuedid` — real display query (connectors + EDID) via the RM's
/// NV04_DISPLAY_COMMON. Read-only; needs /proc/gpuinit first.
/// `/proc/gpusnd` -- audio pipeline state, read back from the hardware.
///
/// Playing to a GPU HDA function can fail in a way that reports success at
/// every layer: the ring drains, the stream descriptor says RUN, LPIB
/// advances, and no call returns an error -- yet the cable carries nothing,
/// because on a GPU the codec is only half the path and the display engine
/// owns the other half. This dump shows both halves.
fn proc_gpusnd_content() -> String {
    let mut s = String::new();
    // ALSA card order (the same order /dev/snd and /dev/dsp<n> use), so
    // "card N" here is hw:N -- audio-probe reads its verdict from this block.
    let devices = super::audio_cards_alsa_order();
    if devices.is_empty() {
        s.push_str("[gpusnd] no audio devices registered\n");
        return s;
    }
    let first = super::first_kernel_audio_card();
    for (idx, d) in devices.iter().enumerate() {
        s.push_str(&format!("[gpusnd] --- card {} ---\n", idx + first));
        s.push_str(&d.diagnostics());
    }
    // The display side, which no amount of codec state can reveal.
    s.push_str(&kernel_hal::drivers::hdmi_audio_status());
    s
}

fn proc_gpuedid_content() -> String {
    let mut s = String::new();
    // UEFI-captured EDID of the active console panel first: this is the real
    // monitor (on the GOP-driving GPU), read by the firmware at power-on with
    // no GPU display bring-up. Available even when the console GPU's GSP
    // display cannot be brought up.
    s.push_str(&format_uefi_edid());
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.bringup_edid());
    }
    if s.is_empty() {
        s.push_str("[gpuedid] no DRM driver with display support\n");
    }
    s
}

/// `/proc/gpucefill` — CE-offload visual test: CE-memset the console GPU's
/// scanout framebuffer to a solid colour (white) via the persistent CeUtils
/// channel. Requires `/proc/gpustep14` (state-load) first. If the screen turns
/// white, the BAR1->VRAM offset is correct and the CE drives the display —
/// green light for the full `ce_blit` present path.
fn proc_gpucefill_content() -> String {
    let mut s = String::new();
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.bringup_ce_fill_fb());
    }
    if s.is_empty() {
        s.push_str("[gpucefill] no DRM driver with CE-offload support\n");
    }
    s
}

/// `/proc/gpucefillp2p` — P2P CE-offload visual test: from the COMPUTE GPU,
/// CE-memset the CONSOLE GPU's scanout framebuffer white over PCIe
/// peer-to-peer. Confirms P2P works (screen turns white) before relying on it
/// for the present path. Requires the compute GPU state-loaded.
fn proc_gpucefillp2p_content() -> String {
    let mut s = String::new();
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.bringup_ce_fill_fb_p2p());
    }
    if s.is_empty() {
        s.push_str("[gpucefillp2p] no DRM driver with P2P CE-offload support\n");
    }
    s
}

/// `/proc/gpusurvive` — read + clear the CMOS survival breadcrumb from the
/// previous console-GPU GSP-boot attempt. On a serial-less box this is the only
/// thing that outlives a SEC2-window wedge (the CPU hangs; the CMOS NVRAM keeps
/// the last milestone + RM narration count across the reboot). Safe/instant:
/// two port I/O reads, no GPU, no bring-up. Reading it clears the breadcrumb.
fn proc_gpusurvive_content() -> String {
    let mut s = String::new();
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.survival_report());
    }
    if s.is_empty() {
        s.push_str("[gpusurvive] no console DRM driver present to read the breadcrumb\n");
    }
    s
}

/// Decode the bootloader-captured UEFI EDID into a human block.
fn format_uefi_edid() -> String {
    use core::fmt::Write;
    let mut s = String::new();
    let Some((e, len)) = zcore_drivers::display::boot_edid() else {
        s.push_str("[gpuedid] === UEFI active-panel EDID: none captured by firmware ===\n");
        return s;
    };
    // Deliberately NOT `drm::boot_edid_block()`, and deliberately its own header
    // check. This is the diagnostic somebody reads when the EDID is the thing
    // under suspicion, so it must be able to describe a block the rest of the
    // kernel would refuse, and dump the raw head below so a bad pointer
    // (garbage) is distinguishable from an empty buffer (zeros). Today
    // `set_boot_edid` already drops an invalid block, so this branch only fires
    // if that rule ever loosens -- which is exactly when it earns its keep.
    let valid = len as usize >= zcore_drivers::display::edid::BLOCK_LEN
        && e[0] == 0x00
        && e[7] == 0x00
        && e[1..=6].iter().all(|&b| b == 0xFF);
    if !valid {
        let _ = writeln!(
            s,
            "[gpuedid] === UEFI active-panel EDID: {} bytes, header INVALID ===",
            len
        );
        // Dump what we captured so a bad pointer (garbage) is distinguishable
        // from an empty buffer (zeros) or a real-but-nonstandard block.
        let _ = write!(s, "[gpuedid] raw head:");
        for b in e[..32].iter() {
            let _ = write!(s, " {:02x}", b);
        }
        let _ = writeln!(s);
        return s;
    }
    // Manufacturer PNP id: bytes 8-9, big-endian, 5-bit packed letters.
    let m = ((e[8] as u16) << 8) | e[9] as u16;
    let l1 = (b'A' - 1 + ((m >> 10) & 0x1f) as u8) as char;
    let l2 = (b'A' - 1 + ((m >> 5) & 0x1f) as u8) as char;
    let l3 = (b'A' - 1 + (m & 0x1f) as u8) as char;
    let product = ((e[11] as u16) << 8) | e[10] as u16;
    let serial =
        (e[12] as u32) | ((e[13] as u32) << 8) | ((e[14] as u32) << 16) | ((e[15] as u32) << 24);
    let year = 1990u32 + e[17] as u32;
    let (cm_w, cm_h) = (e[21] as u32, e[22] as u32);
    let _ = writeln!(
        s,
        "[gpuedid] === UEFI active-panel EDID: {}{}{} product={:#06x} serial={:#010x} year={} (EDID v{}.{}) ===",
        l1, l2, l3, product, serial, year, e[18], e[19]
    );
    let _ = writeln!(
        s,
        "[gpuedid] MONITOR: {}{}{} product={:#06x} year={} -- {}x{} mm",
        l1,
        l2,
        l3,
        product,
        year,
        cm_w * 10,
        cm_h * 10
    );
    // First detailed timing descriptor (byte 54) = preferred/native mode.
    let d = &e[54..72];
    let pclk_khz = (((d[1] as u32) << 8) | d[0] as u32) * 10;
    if pclk_khz != 0 {
        let h_active = (d[2] as u32) | (((d[4] as u32) & 0xF0) << 4);
        let v_active = (d[5] as u32) | (((d[7] as u32) & 0xF0) << 4);
        let _ = writeln!(
            s,
            "[gpuedid] native mode: {}x{} (pixel clock {} kHz)",
            h_active, v_active, pclk_khz
        );
    }
    let _ = write!(s, "[gpuedid] EDID head:");
    for b in e[..32].iter() {
        let _ = write!(s, " {:02x}", b);
    }
    let _ = writeln!(s);
    s
}

/// `/proc/gpudump` — read-only discriminating hardware dump for every NVIDIA
/// GPU (console + secondary): display head liveness, VGA workspace base, PMC,
/// BSI scratch, sysmem flush. NO GSP boot -> ZERO wedge risk. Read this first
/// and diff primary vs secondary to pre-decide the display experiments.
fn proc_gpudump_content() -> String {
    let mut s = String::new();
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        s.push_str(&d.hw_dump());
    }
    if s.is_empty() {
        s.push_str("[gpudump] no DRM driver with bring-up support\n");
    }
    s
}

/// `/proc/gpuroles` — console vs compute NVIDIA GPUs, the DRM nodes each
/// owns, and whether GSP-RM is attached. Pin with `nvidia.compute=BB.DD.F`.
fn proc_gpuroles_content() -> String {
    let mut s = String::new();
    let pin = kernel_hal::boot::cmdline();
    let pinned = pin
        .split([':', ' ', '\t', '\n'])
        .find(|t| t.starts_with("nvidia.compute="));
    if let Some(p) = pinned {
        let _ = writeln!(s, "[gpuroles] cmdline pin: {p}");
    } else {
        let _ = writeln!(
            s,
            "[gpuroles] cmdline pin: (auto — first non-console NVIDIA GPU)"
        );
    }
    let mut n = 0u32;
    for d in kernel_hal::drivers::all_drm().as_vec().iter() {
        let line = d.gpu_role_line();
        if !line.is_empty() {
            n += 1;
            s.push_str(&line);
        }
    }
    if n == 0 {
        s.push_str("[gpuroles] no NVIDIA DRM GPUs\n");
    }
    // Which GPU actually answers each /dev/dri node. This is the map that
    // decides where an ioctl lands, so it is the thing to read when a client
    // has opened a node and is talking to a card it did not expect.
    let nodes = crate::fs::devfs::drm::gpu_nodes();
    if nodes.is_empty() {
        s.push_str("[gpuroles] no /dev/dri nodes\n");
    } else {
        for node in nodes {
            let _ = writeln!(
                s,
                "[gpuroles] /dev/dri/{} + /dev/dri/{} -> {} pci_bdf={:x?} console={}",
                crate::fs::devfs::drm::node_name(node.card_minor()),
                crate::fs::devfs::drm::node_name(node.render_minor()),
                node.driver.name(),
                node.driver.pci_bdf(),
                node.driver.is_console_gpu(),
            );
        }
    }
    s
}

/// `/proc/usbhid`: per-interface USB HID diagnostics — bInterfaceProtocol,
/// subclass, VID:PID, the role we bound it as, and the bytes of the last
/// report seen. On real hardware where no kernel log is reachable, this is how
/// a "cursor drawn but frozen, keyboard fine" mouse is diagnosed: `cat` it from
/// a text VT, move the mouse, `cat` it again. `reports=0` on the pointer means
/// no reports arrive (endpoint/enumeration); a changing `last=[..]` whose bytes
/// don't look like `[buttons, dx, dy, ...]` means a report-ID/non-boot layout.
fn proc_usbhid_content() -> String {
    let mut s = String::new();
    let mut any = false;
    for d in kernel_hal::drivers::all_input().as_vec().iter() {
        let line = d.debug_report();
        if !line.is_empty() {
            any = true;
            s.push_str(&line);
        }
    }
    if !any {
        s.push_str("[usbhid] no USB HID input devices reporting diagnostics\n");
    }
    s
}

/// Empty swap table (header only) — fastfetch falls back to meminfo for swap stats.
fn proc_swaps_content() -> String {
    "Filename\t\tType\t\tSize\t\tUsed\t\tPriority\n".into()
}

/// `/proc/filesystems` — the filesystem types the kernel can mount. Each line is
/// an optional `nodev` (the fs needs no backing block device) followed by a TAB
/// and the type name. Userland (`mount`, `grep`, init scripts) probes this
/// before mounting; a missing file makes tools log
/// `grep: /proc/filesystems: No such file or directory`.
///
/// Every type `parse_fstype` accepts has to be here, because this list is what
/// `mount` with no `-t` tries: a type the kernel mounts but does not declare is
/// a type autodetection can never find. `eclipsefs` -- the kernel's OWN
/// filesystem, and the one an installed disk carries -- was missing, so
/// `mount /dev/sdb1 /mnt` could only ever try btrfs and vfat on it.
/// El texto de `/proc/filesystems`, para que un test pueda comprobar que
/// declara todo lo que `parse_fstype` sabe montar.
#[cfg(test)]
pub(super) fn proc_filesystems_for_test() -> String {
    proc_filesystems_content()
}

fn proc_filesystems_content() -> String {
    "nodev\tsysfs\n\
     nodev\tproc\n\
     nodev\ttmpfs\n\
     nodev\tdevtmpfs\n\
     nodev\tramfs\n\
     nodev\tdevpts\n\
     \teclipsefs\n\
     \tbtrfs\n\
     \tvfat\n"
        .into()
}

fn proc_net_arp_content() -> String {
    // The neighbours are the stack's, which is a process and says the
    // ones of each of its cards (`NEIGH`).
    let ifaces = kernel_hal::net::get_net_device();
    let met = ifaces
        .iter()
        .map(|iface| (iface.get_ifname(), iface.get_neighbours()));
    proc_net_arp_of(met)
}

/// The table of `/proc/net/arp`: a row for each neighbour of IPv4 that
/// the card of each name has `met`. One is "complete" (0x2) for as long
/// as its hardware address is known, as in Linux, where a row stays long
/// after the neighbour was last heard from; and "permanent" too (0x4)
/// when it was written by hand.
fn proc_net_arp_of(
    met: impl Iterator<Item = (String, Vec<zcore_drivers::scheme::NeighbourInfo>)>,
) -> String {
    let mut s = String::from(
        "IP address       HW type     Flags       HW address            Mask     Device\n",
    );
    for (name, neighbours) in met {
        for neighbour in neighbours {
            let IpAddress::Ipv4(address) = neighbour.address else {
                continue;
            };
            // As text first: an address does not pad itself.
            let address = alloc::format!("{address}");
            let h = neighbour.hardware;
            let flags = if neighbour.fixed() { 0x6 } else { 0x2 };
            let _ = writeln!(
                s,
                "{:<16} 0x{:<10x}0x{:<10x}{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}     *        {}",
                address, 1, flags, h[0], h[1], h[2], h[3], h[4], h[5], name
            );
        }
    }
    s
}

fn proc_net_if_inet6_content() -> String {
    let mut s = String::new();
    let ifaces = kernel_hal::net::get_net_device();
    for (idx, iface) in ifaces.iter().enumerate() {
        crate::net::ensure_ipv6_link_local(iface.as_ref());
        let name = iface.get_ifname();
        let ifindex = idx + 1;
        for ip in iface.get_ip_address() {
            if let IpCidr::Ipv6(cidr) = ip {
                let addr = cidr.address();
                if addr.is_unspecified() {
                    continue;
                }
                let mut addr_hex = String::new();
                for &byte in addr.as_bytes() {
                    let _ = write!(addr_hex, "{:02x}", byte);
                }
                let ifindex_hex = format!("{:08x}", ifindex);
                let prefix_hex = format!("{:02x}", cidr.prefix_len());
                let scope_hex = if addr.is_loopback() {
                    "10"
                } else if addr.is_link_local() {
                    "20"
                } else {
                    "00"
                };
                let flags_hex = if addr.is_loopback() { "80" } else { "00" };
                let _ = writeln!(
                    s,
                    "{} {} {} {} {} {}",
                    addr_hex, ifindex_hex, prefix_hex, scope_hex, flags_hex, name
                );
            }
        }
    }
    s
}

/// Resolve an absolute `/proc/...` path without walking the ext2 backing store.
pub(crate) fn lookup_path(
    path: &str,
    follow_times: usize,
    walked: Option<&mut Walked>,
) -> Result<Arc<dyn INode>> {
    let path = path.trim_end_matches('/');
    if path == "/proc" {
        return Ok(PROC_ROOT.clone());
    }
    let rest = path.strip_prefix("/proc/").ok_or(FsError::EntryNotFound)?;
    if rest.is_empty() {
        return Ok(PROC_ROOT.clone());
    }
    PROC_ROOT.lookup_walked(rest, follow_times, walked)
}

// Its own `lazy_static!` block, not an entry in the big one below: that block
// sits exactly on the default `recursion_limit` of 128, and one more entry in it
// stops the crate compiling. A second block costs nothing and keeps the limit a
// local matter instead of a crate-wide attribute that the next entry would have
// to raise again.
lazy_static! {
    /// `/proc/present` -- what the present path did with every frame it put on
    /// the panel (see proc_present_content). `cat` it while a window flickers.
    static ref PROC_PRESENT: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 143,
        generate: proc_present_content,
    });
}

// Own block: `lazy_static!` expands one entry per recursion step and the block
// below is already at the macro's limit, so a 60th entry there stops the crate
// compiling. Splitting costs nothing and is what the next one should do too.
lazy_static! {
    /// `/proc/gpuready` -- read-only console-GPU readiness (see
    /// proc_gpuready_content).
    static ref PROC_GPUREADY: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 145,
        generate: proc_gpuready_content,
    });
    /// `/proc/gpulink` -- what the trips to served nodes cost.
    static ref PROC_GPULINK: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 1000,
        generate: || crate::fs::devfs::served::trips::report(kernel_hal::timer::timer_now().as_micros() as u64),
    });
}

// A block of its own: the one below is at `lazy_static!`'s recursion limit.
lazy_static! {
    static ref PROC_INTERRUPTS: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 169,
        generate: interrupts::proc_interrupts_content,
    });
}

lazy_static! {
    static ref PROC_ROOT: Arc<dyn INode> = Arc::new(ProcRootINode);
    static ref PROC_NET_DIR: Arc<dyn INode> = Arc::new(ProcNetDirINode);
    static ref PROC_SYS_DIR: Arc<dyn INode> = Arc::new(ProcSysDirINode);
    static ref PROC_SYS_KERNEL_DIR: Arc<dyn INode> = Arc::new(ProcSysKernelDirINode);
    static ref PROC_PERF_PARANOID: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 42,
        generate: proc_perf_event_paranoid_content,
    }));
    static ref PROC_KPTR_RESTRICT: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 43,
        generate: proc_kptr_restrict_content,
    }));
    static ref PROC_PERF_DIR: Arc<dyn INode> = Arc::new(ProcPerfDirINode);
    static ref PROC_PERF_SYSCALLS: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 44,
        generate: proc_perf_syscalls_content,
    });
    static ref PROC_PERF_TASKS: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 46,
        generate: proc_perf_tasks_content,
    });
    static ref PROC_PERF_TOP: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 47,
        generate: proc_perf_top_content,
    });
    static ref PROC_PERF_KERNEL: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 48,
        generate: proc_perf_kernel_content,
    });
    static ref PROC_SELF_SYM: Arc<dyn INode> = Arc::new(ProcSelfSymINode { thread: false });
    static ref PROC_MEMINFO: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 11,
        generate: proc_meminfo_content,
    });
    static ref PROC_SYSCALLS: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 137,
        generate: proc_syscalls_content,
    });
    static ref PROC_MEMHOGS: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 109,
        generate: proc_memhogs_content,
    });
    static ref PROC_KHEAP: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 111,
        generate: proc_kheap_content,
    });
    static ref PROC_CPUINFO: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 12,
        generate: proc_cpuinfo_content,
    });
    /// `/proc/gpudbg` — on-demand, read-only GPU register/state dump for the GPU
    /// copy-engine bring-up. Re-reads live each `cat`, so it doubles as the dev
    /// loop: change the driver's `debug_dump`, rebuild, `cat /proc/gpudbg`.
    /// `/proc/oops` — contained kernel faults, recorded in RAM by the fault
    /// path (which cannot touch a filesystem) and drained to
    /// `/var/log/oops.log` by userspace. See `kernel_hal::oops_log`.
    static ref PROC_OOPS: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 121,
        generate: proc_oops_content,
    });
    static ref PROC_GPUDBG: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 99,
        generate: proc_gpudbg_content,
    });
    /// `/proc/bootprofile` — boot-time file-access trace + desktop preload list.
    static ref PROC_BOOTPROFILE: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 131,
        generate: proc_bootprofile_content,
    });
    /// `/proc/gpustep5` — opt-in: real vendored RM core attach
    /// (`nvidia_rm_sys::rm_init::attach_gpu`). Moved out of `/proc/gpudbg`
    /// after it hung real hardware on a plain `cat`.
    static ref PROC_GPUSTEP5: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 95,
        generate: proc_gpustep5_content,
    });
    /// `/proc/gpustep6` — opt-in: real `kgspInitRm` GSP-RM boot. Requires
    /// `/proc/gpustep5` to have succeeded first.
    static ref PROC_GPUSTEP6: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 94,
        generate: proc_gpustep6_content,
    });
    /// `/proc/gpustep7` â GSP static-info readback (see proc_gpustep7_content).
    static ref PROC_GPUSTEP7: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 93,
        generate: proc_gpustep7_content,
    });
    /// `/proc/gpustep8` â live-GSP RM API control demo (see proc_gpustep8_content).
    static ref PROC_GPUSTEP8: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 92,
        generate: proc_gpustep8_content,
    });
    /// `/proc/gpustep9` â full device state bring-up (see proc_gpustep9_content).
    static ref PROC_GPUSTEP9: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 91,
        generate: proc_gpustep9_content,
    });
    /// `/proc/gpustep10` -- CE data-movement verify (see proc_gpustep10_content).
    static ref PROC_GPUSTEP10: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 90,
        generate: proc_gpustep10_content,
    });
    /// `/proc/gpustep14` -- console GPU full bring-up chain (see
    /// proc_gpustep14_content).
    static ref PROC_GPUSTEP14: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 85,
        generate: proc_gpustep14_content,
    });
    /// `/proc/gpustep15` -- GR engine GPC/TPC/SM config probe (see
    /// proc_gpustep15_content).
    static ref PROC_GPUSTEP15: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 84,
        generate: proc_gpustep15_content,
    });
    /// `/proc/gpustep16` -- GR allocation ladder (see proc_gpustep16_content).
    static ref PROC_GPUSTEP16: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 83,
        generate: proc_gpustep16_content,
    });
    /// `/proc/gpustep17` -- compute channel bring-up (see proc_gpustep17_content).
    static ref PROC_GPUSTEP17: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 81,
        generate: proc_gpustep17_content,
    });
    /// `/proc/gpustep18` -- first Eclipse-authored GPU submission (see
    /// proc_gpustep18_content).
    static ref PROC_GPUSTEP18: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 80,
        generate: proc_gpustep18_content,
    });
    /// `/proc/gpustep19` -- first real compute launch (see
    /// proc_gpustep19_content).
    static ref PROC_GPUSTEP19: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 79,
        generate: proc_gpustep19_content,
    });
    /// `/proc/gpustep20` -- kernel store, triple verified (see
    /// proc_gpustep20_content).
    static ref PROC_GPUSTEP20: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 78,
        generate: proc_gpustep20_content,
    });
    /// `/proc/gpustep21` -- 32-thread kernel, per-thread verified (see
    /// proc_gpustep21_content).
    static ref PROC_GPUSTEP21: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 77,
        generate: proc_gpustep21_content,
    });
    /// `/proc/gpustep22` -- chip-scale grid, verified (see
    /// proc_gpustep22_content).
    static ref PROC_GPUSTEP22: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 76,
        generate: proc_gpustep22_content,
    });
    /// `/proc/gpustep23` -- integer SAXPY (see proc_gpustep23_content).
    static ref PROC_GPUSTEP23: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 75,
        generate: proc_gpustep23_content,
    });
    /// `/proc/gpuinit` -- one-cat compute bring-up chain (steps 5,6,9,16,17).
    static ref PROC_GPUINIT: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 101,
        generate: proc_gpuinit_content,
    });
    /// `/proc/gpubench` -- integer-ALU GIOPS benchmark.
    static ref PROC_GPUBENCH: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 102,
        generate: proc_gpubench_content,
    });
    /// `/proc/gpuedid` -- real display query (connectors + EDID).
    static ref PROC_GPUEDID: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 103,
        generate: proc_gpuedid_content,
    });
    /// `/proc/gpusnd` -- what every audio device and its codec are actually
    /// doing, plus whether the GPU display engine was ever told to transmit
    /// audio. The dump that tells silence-with-no-error apart from a genuinely
    /// dead stream.
    static ref PROC_GPUSND: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 141,
        generate: proc_gpusnd_content,
    });
    /// `/proc/gpusurvive` -- CMOS survival breadcrumb from the previous
    /// console-GPU boot attempt (see proc_gpusurvive_content).
    static ref PROC_GPUSURVIVE: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 104,
        generate: proc_gpusurvive_content,
    });
    /// `/proc/gpucefill` -- CE-offload visual test (see proc_gpucefill_content).
    static ref PROC_GPUCEFILL: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 105,
        generate: proc_gpucefill_content,
    });
    /// `/proc/gpucefillp2p` -- P2P CE-offload visual test (see
    /// proc_gpucefillp2p_content).
    static ref PROC_GPUCEFILLP2P: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 106,
        generate: proc_gpucefillp2p_content,
    });
    /// `/proc/gpuroles` -- console vs compute NVIDIA GPU map.
    static ref PROC_GPUROLES: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 107,
        generate: proc_gpuroles_content,
    });
    /// `/proc/usbhid` -- USB HID pointer/keyboard diagnostics (see
    /// proc_usbhid_content). `cat` it from a text VT to debug a dead mouse.
    static ref PROC_USBHID: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 142,
        generate: proc_usbhid_content,
    });
    /// `/proc/gpudump` -- read-only discriminating HW dump, both GPUs (see
    /// proc_gpudump_content).
    static ref PROC_GPUDUMP: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 87,
        generate: proc_gpudump_content,
    });
    static ref PROC_SWAPS: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 18,
        generate: proc_swaps_content,
    });
    static ref PROC_UPTIME: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 13,
        generate: proc_uptime_content,
    });
    static ref PROC_STAT: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 15,
        generate: proc_stat_content,
    });
    static ref PROC_LOADAVG: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 16,
        generate: proc_loadavg_content,
    });
    static ref PROC_DISKSTATS: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 164,
        generate: diskstats::proc_diskstats_content,
    });
    static ref PROC_DEVICES: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 1006,
        generate: proc_devices_content,
    });
    static ref PROC_FILESYSTEMS: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 49,
        generate: proc_filesystems_content,
    });
    static ref PROC_HUNTER: Arc<dyn INode> = Arc::new(ProcHunterINode);
    static ref PROC_HUNTER_SCAN: Arc<dyn INode> = Arc::new(ProcHunterScanINode);
    static ref PROC_HUNTER_NET: Arc<dyn INode> = Arc::new(ProcHunterNetINode);
    static ref PROC_HUNTER_FEED: Arc<dyn INode> = Arc::new(ProcHunterFeedINode);
    /// hunter's firewall: its rules and open questions, read-only. The answers
    /// go to `/proc/hunter` as `net ...` directives, like every other change.
    static ref PROC_HUNTER_FIREWALL: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 163,
        generate: hunter::firewall::render,
    });
    static ref PROC_HUNTER_BOOT: Arc<dyn INode> = Arc::new(ProcHunterBootINode);
    static ref PROC_NET_DEV: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 30,
        generate: proc_net_dev_content,
    });
    static ref PROC_NET_ROUTE: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 31,
        generate: proc_net_route_content,
    });
    static ref PROC_NET_ARP: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 32,
        generate: proc_net_arp_content,
    });
    static ref PROC_NET_IF_INET6: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 33,
        generate: proc_net_if_inet6_content,
    });
}

// Second block: lazy_static! is recursive over its items and the main block
// above is already at the macro recursion limit.
lazy_static! {
    static ref PROC_PERF_KTOP: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 113,
        generate: proc_perf_ktop_content,
    });
    static ref PROC_PERF_CPU: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 172,
        generate: proc_perf_cpu_content,
    });
    static ref PROC_VERSION: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 50,
        generate: proc_version_content,
    });
    static ref PROC_CMDLINE: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 110,
        generate: proc_cmdline_content,
    });
    static ref PROC_SYS_HOSTNAME: Arc<dyn INode> = Arc::new(ProcSysWritableINode {
        inode: 51,
        generate: proc_sys_hostname_content,
        store: store_hostname,
    });
    static ref PROC_SYS_DOMAINNAME: Arc<dyn INode> = Arc::new(ProcSysWritableINode {
        inode: 52,
        generate: proc_sys_domainname_content,
        store: store_domainname,
    });
    static ref PROC_SYS_OSTYPE: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 53,
        generate: proc_sys_ostype_content,
    }));
    static ref PROC_SYS_OSRELEASE: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 54,
        generate: proc_sys_osrelease_content,
    }));
    static ref PROC_SYS_VERSION: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 55,
        generate: proc_sys_version_content,
    }));
    static ref PROC_SYS_PID_MAX: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 56,
        generate: proc_sys_pid_max_content,
    }));
    static ref PROC_SYS_NGROUPS_MAX: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 57,
        generate: proc_sys_ngroups_max_content,
    }));
    static ref PROC_SYS_THREADS_MAX: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 58,
        generate: proc_sys_threads_max_content,
    }));
    static ref PROC_SYS_OVERFLOWUID: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        // Its own: 107 is `/proc/gpuroles`'s.
        inode: 112,
        generate: proc_sys_overflowuid_content,
    }));
    static ref PROC_SYS_OVERFLOWGID: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 108,
        generate: proc_sys_overflowgid_content,
    }));
    static ref PROC_SYS_KERNEL_RANDOM_DIR: Arc<dyn INode> = Arc::new(ProcSysKernelRandomDirINode);
    static ref PROC_SYS_KERNEL_SECCOMP_DIR: Arc<dyn INode> = Arc::new(ProcSysKernelSeccompDirINode);
    static ref PROC_SYS_SECCOMP_ACTIONS: Arc<dyn INode> =
        Arc::new(ProcSysValueINode(ProcSeqINode {
            inode: 115,
            generate: proc_sys_seccomp_actions_content,
        }));
    static ref PROC_SYS_BOOT_ID: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 60,
        generate: proc_sys_boot_id_content,
    }));
    static ref PROC_SYS_UUID: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 61,
        generate: proc_sys_uuid_content,
    }));
    static ref PROC_SYSVIPC_DIR: Arc<dyn INode> = Arc::new(ProcSysvipcDirINode);
    static ref PROC_SYSVIPC_MSG: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 22,
        generate: proc_sysvipc_msg_content,
    });
    static ref PROC_SYSVIPC_SEM: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 23,
        generate: proc_sysvipc_sem_content,
    });
    static ref PROC_SYSVIPC_SHM: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 24,
        generate: proc_sysvipc_shm_content,
    });
    static ref PROC_SYS_VM_DIR: Arc<dyn INode> = Arc::new(ProcSysVmDirINode);
    static ref PROC_SYS_OVERCOMMIT: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 63,
        generate: proc_sys_overcommit_content,
    }));
    static ref PROC_SYS_CAP_LAST_CAP: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 1001,
        generate: proc_sys_cap_last_cap_content,
    }));
    static ref PROC_SYS_RANDOMIZE_VA_SPACE: Arc<dyn INode> =
        Arc::new(ProcSysValueINode(ProcSeqINode {
            inode: 1002,
            generate: proc_sys_randomize_va_space_content,
        }));
    static ref PROC_SYS_MMAP_MIN_ADDR: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 1003,
        generate: proc_sys_mmap_min_addr_content,
    }));
    static ref PROC_SYS_FILE_NR: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 1004,
        generate: proc_sys_file_nr_content,
    }));
    static ref PROC_SYS_MAX_MAP_COUNT: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 64,
        generate: proc_sys_max_map_count_content,
    }));
    static ref PROC_SYS_DROP_CACHES: Arc<dyn INode> = Arc::new(ProcSysWritableINode {
        inode: 74,
        generate: proc_sys_drop_caches_content,
        store: store_drop_caches,
    });
    static ref PROC_SYS_FS_DIR: Arc<dyn INode> = Arc::new(ProcSysFsDirINode);
    static ref PROC_SYS_FILE_MAX: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 66,
        generate: proc_sys_file_max_content,
    }));
    static ref PROC_SYS_NR_OPEN: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 67,
        generate: proc_sys_nr_open_content,
    }));
    static ref PROC_SYS_PIPE_MAX_SIZE: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 68,
        generate: proc_sys_pipe_max_size_content,
    }));
    static ref PROC_SYS_FS_INOTIFY_DIR: Arc<dyn INode> = Arc::new(ProcSysFsInotifyDirINode);
    static ref PROC_SYS_INOTIFY_MAX_USER_WATCHES: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 25,
        generate: proc_sys_inotify_max_user_watches_content,
    }));
    static ref PROC_SYS_INOTIFY_MAX_USER_INSTANCES: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 26,
        generate: proc_sys_inotify_max_user_instances_content,
    }));
    static ref PROC_SYS_INOTIFY_MAX_QUEUED_EVENTS: Arc<dyn INode> = Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: 27,
        generate: proc_sys_inotify_max_queued_events_content,
    }));
    static ref PROC_NET_TCP: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 70,
        generate: proc_net_tcp_content,
    });
    static ref PROC_NET_UDP: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 71,
        generate: proc_net_udp_content,
    });
    static ref PROC_NET_UNIX: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 72,
        generate: proc_net_unix_content,
    });
    static ref PROC_NET_TCP6: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 88,
        generate: proc_net_tcp6_content,
    });
    static ref PROC_NET_UDP6: Arc<dyn INode> = Arc::new(ProcSeqINode {
        inode: 89,
        generate: proc_net_udp6_content,
    });
    static ref PROC_KBD: Arc<dyn INode> = Arc::new(ProcSysWritableINode {
        inode: 73,
        generate: proc_kbd_content,
        store: store_kbd,
    });
}

#[cfg(test)]
mod gpuready_tests {
    //! `/proc/gpuready` is read in a loop by a boot deciding whether to start
    //! the compositor yet, so its first line has to be decidable on its own
    //! and its three answers have to stay three.

    use super::*;

    fn line(name: &str) -> String {
        String::from(name)
    }

    #[test]
    fn no_console_gpu_at_all_says_none_and_not_waiting() {
        let out = gpuready_report(true, core::iter::empty());
        assert_eq!(
            out, "gpuready: none\n",
            "a box with no console GPU must not read as `waiting`: whoever is \
             waiting would wait out its whole timeout for nothing"
        );
    }

    /// A box where nobody scheduled a bring-up must not be told to wait for
    /// one. The card is there and answers `rm=no` for the whole uptime, so
    /// reporting what it answers held every `nvidia.noconsole_gpu` boot at a
    /// black screen for the waiter's full timeout before the session started
    /// -- waiting on something that was never going to happen.
    #[test]
    fn a_bring_up_nobody_scheduled_is_not_something_to_wait_for() {
        let out = gpuready_report(
            false,
            alloc::vec![(false, line("17:00.0 GeForce RTX 2060 Super: rm=no gr=no"))].into_iter(),
        );
        assert!(
            out.starts_with("gpuready: none\n"),
            "a card nobody is bringing up is `none` (start now), never `waiting`: {:?}",
            out
        );
        assert!(
            !out.contains("rm=no"),
            "reporting the card's state here invites a reader to poll it: {:?}",
            out
        );
    }

    #[test]
    fn a_card_that_is_not_there_yet_says_waiting() {
        let out = gpuready_report(
            true,
            alloc::vec![(false, line("17:00.0 GeForce RTX 2060 Super: rm=yes gr=no"))].into_iter(),
        );
        assert!(
            out.starts_with("gpuready: waiting\n"),
            "the verdict has to be the whole first line: {:?}",
            out
        );
        assert!(out.contains("rm=yes gr=no"), "{:?}", out);
    }

    #[test]
    fn a_card_with_its_ladder_built_says_ready() {
        let out = gpuready_report(
            true,
            alloc::vec![(true, line("17:00.0 GeForce RTX 2060 Super: rm=yes gr=yes"))].into_iter(),
        );
        assert!(out.starts_with("gpuready: ready\n"), "{:?}", out);
    }

    #[test]
    fn one_card_short_holds_the_whole_verdict_back() {
        // Two cards is the configuration this was written for, and the
        // verdict is about the console one being usable -- an `any` here
        // instead of an `all` would call the box ready while the card that
        // scans out the screen is still cold.
        let out = gpuready_report(
            true,
            alloc::vec![
                (true, line("17:00.0 una: rm=yes gr=yes")),
                (false, line("65:00.0 otra: rm=yes gr=no")),
            ]
            .into_iter(),
        );
        assert!(out.starts_with("gpuready: waiting\n"), "{:?}", out);
        assert!(out.contains("una") && out.contains("otra"), "{:?}", out);
    }

    #[test]
    fn the_detail_is_one_line_per_card_under_the_verdict() {
        let out = gpuready_report(
            true,
            alloc::vec![
                (true, line("17:00.0 una: rm=yes gr=yes")),
                (true, line("65:00.0 otra: rm=yes gr=yes")),
            ]
            .into_iter(),
        );
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3, "{:?}", out);
        assert_eq!(lines[0], "gpuready: ready");
    }
}

#[cfg(test)]
mod proc_inode_tests {
    //! Every entry of `/proc` had to have an inode number of its own, and
    //! did not: `/proc/self` was `/proc/cpuinfo`'s, `/proc/sys/kernel/
    //! overflowuid` was `/proc/gpuroles`'s, `/proc/<pid>` sat on the fixed
    //! files' numbers, and the nine files under a process were one inode.

    use super::*;
    use crate::process::LinuxProcess;
    use alloc::collections::BTreeMap;
    use rcore_fs_ramfs::RamFS;

    /// Walk the fixed part of `/proc` (no process directories, no `self`),
    /// collecting `(path, inode)`.
    fn fixed_entries(dir: &Arc<dyn INode>, path: &str, out: &mut Vec<(String, usize)>) {
        let mut i = 0;
        while let Ok(name) = dir.get_entry(i) {
            i += 1;
            if name == "." || name == ".." || name == "self" || name.parse::<u64>().is_ok() {
                continue;
            }
            let child = dir
                .find(&name)
                .unwrap_or_else(|e| panic!("{}/{}: {:?}", path, name, e));
            let md = child.metadata().unwrap();
            let child_path = alloc::format!("{}/{}", path, name);
            out.push((child_path.clone(), md.inode));
            if md.type_ == FileType::Dir {
                fixed_entries(&child, &child_path, out);
            }
        }
    }

    fn duplicates(entries: &[(String, usize)]) -> Vec<(usize, Vec<String>)> {
        let mut by_inode: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        for (path, inode) in entries {
            by_inode.entry(*inode).or_default().push(path.clone());
        }
        by_inode
            .into_iter()
            .filter(|(_, paths)| paths.len() > 1)
            .collect()
    }

    #[test]
    fn every_fixed_file_of_proc_has_an_inode_of_its_own_below_the_pids() {
        let root: Arc<dyn INode> = PROC_ROOT.clone();
        let mut entries = alloc::vec![(String::from("/proc"), root.metadata().unwrap().inode)];
        fixed_entries(&root, "/proc", &mut entries);
        assert!(
            entries.len() > 50,
            "the walk saw the tree: {}",
            entries.len()
        );
        assert_eq!(duplicates(&entries), Vec::new());
        for (path, inode) in &entries {
            assert!(
                *inode < PID_INODE_BASE,
                "{} at {} is in the pid range",
                path,
                inode
            );
        }
        // The two that shared a number with another file.
        let inode_of = |name: &str| root.find(name).unwrap().metadata().unwrap().inode;
        assert_ne!(inode_of("self"), inode_of("cpuinfo"));
        assert_ne!(inode_of("self"), inode_of("thread-self"));
        assert_ne!(
            PROC_SYS_DIR
                .find("kernel")
                .unwrap()
                .find("overflowuid")
                .unwrap()
                .metadata()
                .unwrap()
                .inode,
            inode_of("gpuroles")
        );
    }

    #[test]
    fn a_process_s_directory_and_each_file_under_it_are_distinct_inodes() {
        // Every entry the directory lists, looked up by its name, so none can
        // be left out: the list was written by hand, `limits` was not on it,
        // and it had the inode of `fd`. `..` is `/proc`, and the links (`exe`,
        // `cwd`, `root`) are inode 0 whoever's they are.
        let inodes_of = |pid: u64| -> Vec<(&'static str, usize)> {
            let dir = ProcPidDirINode { pid };
            ProcPidDirINode::entries()
                .iter()
                .filter(|&&name| name != "..")
                .filter_map(|&name| {
                    let m = dir.find(name).unwrap().metadata().unwrap();
                    (m.type_ != FileType::SymLink).then_some((name, m.inode))
                })
                .collect()
        };
        // The files answer `metadata` from the process, so it must exist.
        let pids = [4601u64, 4607, 4661];
        let _alive: Vec<Arc<Process>> = pids
            .iter()
            .map(|&pid| {
                // Under `ROOT_JOB`, where `/proc` looks processes up.
                Process::create_with_fixed_id_ext(
                    &ROOT_JOB,
                    pid,
                    "ino",
                    LinuxProcess::new(RamFS::new(), 0),
                )
                .unwrap()
            })
            .collect();
        let mut all: Vec<(String, usize)> = Vec::new();
        for pid in pids {
            let inodes = inodes_of(pid);
            assert!(inodes.iter().any(|&(name, _)| name == "fdinfo"));
            for (name, inode) in inodes {
                assert!(inode >= PID_INODE_BASE, "{}/{} at {}", pid, name, inode);
                all.push((alloc::format!("{}/{}", pid, name), inode));
            }
        }
        assert_eq!(duplicates(&all), Vec::new());
    }

    #[test]
    fn the_fd_directory_of_a_process_is_its_own_inode_too() {
        // `/proc/61/fd` was `40 + 61 = 101`, the inode of `/proc/1`.
        let proc = Process::create_with_fixed_id_ext(
            &Job::root(),
            4501,
            "fd",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        let fd_dir = super::super::proc_self::ProcSelfFdDir {
            process: proc.clone(),
            listing: Default::default(),
        };
        let inode = fd_dir.metadata().unwrap().inode;
        assert_eq!(inode, pid_inode(4501, PID_FD_DIR_SLOT));
        assert_ne!(
            inode,
            ProcPidDirINode { pid: 4501 }.metadata().unwrap().inode
        );
        assert_ne!(
            inode,
            ProcPidDirINode { pid: 4461 }.metadata().unwrap().inode
        );
    }
}

#[cfg(test)]
mod stat_file_tests {
    //! `/proc/stat` said `btime 0`, `intr 0` and gave the number of live
    //! processes as `processes`: `ps -o lstart` dated every process to 1970
    //! and `vmstat` had no forks or interrupts per second to show.

    use super::*;
    use crate::process::LinuxProcess;
    use rcore_fs_ramfs::RamFS;

    fn line_value(text: &str, key: &str) -> u64 {
        text.lines()
            .find_map(|line| {
                line.strip_prefix(key)
                    .and_then(|rest| rest.strip_prefix(' '))
            })
            .unwrap_or_else(|| panic!("{} in {:?}", key, text))
            .trim()
            .parse()
            .unwrap()
    }

    #[test]
    fn btime_is_the_wall_clock_minus_the_uptime() {
        assert_eq!(
            boot_time_secs(Duration::from_secs(1_700_000_100), Duration::from_secs(100)),
            1_700_000_000
        );
        // Seconds, whole: `ps` reads an integer.
        assert_eq!(
            boot_time_secs(Duration::from_millis(10_900), Duration::from_millis(400)),
            10
        );
        // A wall clock behind the uptime is a clock nobody set, not a wrap.
        assert_eq!(
            boot_time_secs(Duration::from_secs(5), Duration::from_secs(50)),
            0
        );
        // And the file carries it: what the two clocks say around the read.
        let before = boot_time_secs(
            kernel_hal::timer::timer_now_realtime(),
            kernel_hal::timer::timer_now(),
        );
        let btime = line_value(&proc_stat_content(), "btime");
        let after = boot_time_secs(
            kernel_hal::timer::timer_now_realtime(),
            kernel_hal::timer::timer_now(),
        );
        assert!(
            before.saturating_sub(1) <= btime && btime <= after + 1,
            "{}",
            btime
        );
        assert!(btime > 0);
    }

    #[test]
    fn processes_counts_the_forks_since_boot_not_the_processes_alive() {
        let before = line_value(&proc_stat_content(), "processes");
        let created = Process::create_with_fixed_id_ext(
            &Job::root(),
            4401,
            "stat",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        let alive = all_processes().len() as u64;
        let with_one_more = line_value(&proc_stat_content(), "processes");
        assert!(
            with_one_more >= before + 1,
            "{} then {}",
            before,
            with_one_more
        );
        // It is a counter of births, so it does not track how many live.
        drop(created);
        assert!(line_value(&proc_stat_content(), "processes") >= with_one_more);
        assert!(
            with_one_more >= alive,
            "{} forks, {} alive",
            with_one_more,
            alive
        );
    }

    #[test]
    fn intr_is_the_interrupts_handled_since_boot() {
        let before = line_value(&proc_stat_content(), "intr");
        for _ in 0..3 {
            kernel_hal::kstats::note_irq(0xF2);
        }
        assert!(line_value(&proc_stat_content(), "intr") >= before + 3);
    }
}

/// `ipcs` walks `/proc/sysvipc/{msg,sem,shm}`; a table that is not there is
/// a mechanism whose objects nobody can list or clean up.
#[cfg(test)]
mod sysvipc_dir_tests {
    use super::*;

    fn read_all(inode: &Arc<dyn INode>) -> String {
        let mut buf = alloc::vec![0u8; 4096];
        let n = inode.read_at(0, &mut buf).unwrap();
        String::from_utf8(buf[..n].to_vec()).unwrap()
    }

    #[test]
    fn the_directory_lists_and_resolves_all_three_tables() {
        let dir = PROC_SYSVIPC_DIR.clone();
        let mut names = alloc::vec::Vec::new();
        let mut i = 0;
        while let Ok(name) = dir.get_entry(i) {
            names.push(name);
            i += 1;
        }
        for table in ["msg", "sem", "shm"] {
            assert!(names.iter().any(|n| n == table), "{} is listed", table);
            let inode = dir
                .find(table)
                .unwrap_or_else(|_| panic!("{} resolves", table));
            let text = read_all(&inode);
            assert!(
                text.starts_with("       key "),
                "{} reads as a kernel table:\n{}",
                table,
                text
            );
        }
        assert!(dir.find("nope").is_err());
    }

    #[test]
    fn each_table_has_its_own_inode() {
        let sem = PROC_SYSVIPC_DIR
            .find("sem")
            .unwrap()
            .metadata()
            .unwrap()
            .inode;
        let shm = PROC_SYSVIPC_DIR
            .find("shm")
            .unwrap()
            .metadata()
            .unwrap()
            .inode;
        let msg = PROC_SYSVIPC_DIR
            .find("msg")
            .unwrap()
            .metadata()
            .unwrap()
            .inode;
        assert!(sem != shm && shm != msg && sem != msg);
        assert!(
            read_all(&PROC_SYSVIPC_DIR.find("sem").unwrap()).contains("semid"),
            "sem is the semaphore table"
        );
        assert!(
            read_all(&PROC_SYSVIPC_DIR.find("shm").unwrap()).contains("shmid"),
            "shm is the shared-memory table"
        );
    }
}

#[cfg(test)]
mod dir_shape_tests {
    //! What a directory of `/proc` looks like to a walker: its entries and its
    //! link count. Both were wrong in ways only a tool notices.

    use super::*;

    fn names(dir: &Arc<dyn INode>) -> alloc::vec::Vec<String> {
        let mut out = alloc::vec::Vec::new();
        let mut i = 0;
        while let Ok(name) = dir.get_entry(i) {
            out.push(name);
            i += 1;
        }
        out
    }

    /// `/proc/net` was the one directory whose listing had no `.` and no `..`,
    /// so `ls -a` showed neither although `find()` resolved both.
    #[test]
    fn proc_net_lists_dot_and_dotdot_like_every_other_directory() {
        let dir = PROC_NET_DIR.clone();
        let names = names(&dir);
        assert_eq!(names.first().map(|s| s.as_str()), Some("."));
        assert_eq!(names.get(1).map(|s| s.as_str()), Some(".."));
        // And the tables are still all there, after the two.
        for table in [
            "dev", "route", "arp", "if_inet6", "tcp", "udp", "unix", "tcp6", "udp6",
        ] {
            assert!(names.iter().any(|n| n == table), "{} is listed", table);
        }
        assert_eq!(names.len(), 11);
    }

    /// Every listed name resolves, which is the property that makes a listing
    /// walkable: `fts(3)` looks up what `readdir` handed it.
    #[test]
    fn every_name_proc_net_lists_resolves() {
        let dir = PROC_NET_DIR.clone();
        for name in names(&dir) {
            assert!(dir.find(&name).is_ok(), "{} resolves", name);
        }
    }

    /// A live directory reports at least two links. Zero reads as removed, and
    /// `fts(3)` subtracts 2 from it to decide how far to descend.
    #[test]
    fn no_proc_directory_claims_to_have_no_links() {
        let dirs: alloc::vec::Vec<(&str, Arc<dyn INode>)> = alloc::vec![
            ("/proc", PROC_ROOT.clone()),
            ("/proc/net", PROC_NET_DIR.clone()),
            ("/proc/sysvipc", PROC_SYSVIPC_DIR.clone()),
            ("/proc/sys", PROC_SYS_DIR.clone()),
            ("/proc/perf", PROC_PERF_DIR.clone()),
        ];
        for (path, dir) in dirs {
            let m = dir.metadata().unwrap();
            assert_eq!(m.type_, FileType::Dir, "{} is a directory", path);
            assert!(m.nlinks >= 2, "{} has {} links", path, m.nlinks);
        }
    }

    /// And a directory that holds directories says so: `/proc/sys` has
    /// `kernel`, `vm` and `fs` under it, so 2 + 3.
    /// `0o555`, not `0o755`: nothing creates a file in `/proc`, and the write
    /// bit is what makes `cp -r`, `rsync` and `rm -r` try before being told
    /// no by the directory itself.
    #[test]
    fn a_proc_directory_is_read_only_to_everyone_root_included() {
        let m = dir_metadata(7, 3);
        assert_eq!(m.mode, 0o555);
        assert_eq!(m.type_, FileType::Dir);
        assert_eq!(m.nlinks, 5);
        assert_eq!((m.uid, m.gid), (0, 0));
    }

    #[test]
    fn a_directory_counts_its_subdirectories_in_its_links() {
        assert_eq!(PROC_SYS_DIR.metadata().unwrap().nlinks, 5);
        assert_eq!(
            PROC_SYS_DIR
                .find("kernel")
                .unwrap()
                .metadata()
                .unwrap()
                .nlinks,
            4,
            "/proc/sys/kernel holds random and seccomp"
        );
        assert_eq!(
            PROC_SYS_DIR.find("vm").unwrap().metadata().unwrap().nlinks,
            2,
            "/proc/sys/vm holds only files"
        );
    }
}

#[cfg(test)]
mod sysctl_tests {
    use super::*;

    #[test]
    fn drop_caches_takes_1_to_4_and_nothing_else() {
        assert_eq!(drop_caches_scope("1"), Ok((true, false)));
        assert_eq!(drop_caches_scope("2"), Ok((false, true)));
        assert_eq!(drop_caches_scope("3"), Ok((true, true)));
        assert_eq!(drop_caches_scope(" 3 "), Ok((true, true)));
        // 4 is "stop logging the drops" and drops nothing: the sysctl is
        // `proc_dointvec_minmax` from `SYSCTL_ONE` to `SYSCTL_FOUR`, so
        // `echo 4 > drop_caches` succeeds on Linux. It used to be `EINVAL`.
        assert_eq!(drop_caches_scope("4"), Ok((false, false)));
        for bad in ["0", "5", "", "drop", "13"] {
            assert_eq!(
                drop_caches_scope(bad),
                Err(FsError::InvalidParam),
                "{bad:?}"
            );
        }
    }

    /// `echo 3 > /proc/sys/vm/drop_caches`: found, written, and read back as 0.
    #[test]
    fn drop_caches_is_listed_writable_and_reads_zero() {
        let file = PROC_SYS_VM_DIR.find("drop_caches").unwrap();
        assert_eq!(file.write_at(0, b"3\n").unwrap(), 2);
        let mut buf = [0u8; 8];
        let n = file.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"0\n");
        assert!(file.write_at(0, b"7\n").is_err());
    }

    #[test]
    fn writable_hostname_trims_newline_and_roundtrips() {
        let inode = ProcSysWritableINode {
            inode: 999,
            generate: proc_sys_hostname_content,
            store: store_hostname,
        };
        // `echo testbox > /proc/sys/kernel/hostname` sends the newline too.
        let written = inode.write_at(0, b"testbox\n").unwrap();
        assert_eq!(written, 8);
        assert_eq!(crate::uname::hostname(), "testbox");
        let mut buf = [0u8; 32];
        let read = inode.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf[..read], b"testbox\n");
        // Oversized names are rejected like sethostname(2) does.
        assert!(inode.write_at(0, &[b'a'; 65]).is_err());
    }

    #[test]
    fn uuid_v4_has_rfc4122_shape() {
        let s = format_uuid_v4([0u8; 16]);
        assert_eq!(s.len(), 36);
        let parts: alloc::vec::Vec<usize> = s.split('-').map(str::len).collect();
        assert_eq!(parts, [8, 4, 4, 4, 12]);
        // Version nibble is 4; variant nibble is one of 8/9/a/b.
        assert_eq!(s.as_bytes()[14], b'4');
        assert!(matches!(s.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
    }

    /// `HOST_NAME_MAX` is the last length that FITS, not the first one that
    /// does not: a name of exactly 64 characters is one `sethostname(2)`
    /// takes, and refusing it here would be `/proc` and the syscall
    /// disagreeing about the same machine's name.
    #[test]
    fn a_name_of_exactly_the_longest_allowed_still_fits() {
        let longest = alloc::string::String::from_utf8(alloc::vec![
            b'a';
            crate::uname::HOST_NAME_MAX
        ])
        .unwrap();
        assert!(name_fits(&longest));
        assert!(!name_fits(&alloc::format!("{}a", longest)));
        assert!(name_fits(""));
    }

    /// `/proc/sys/kernel/domainname` writes the domain name. It shares its
    /// length rule with the host name and nothing else: a write here that
    /// landed on the host name would rename the machine from `dnsdomainname`.
    #[test]
    fn the_domainname_is_written_where_the_domainname_is_read() {
        let inode = ProcSysWritableINode {
            inode: 996,
            generate: proc_sys_domainname_content,
            store: store_domainname,
        };
        inode.write_at(0, b"silo.example\n").unwrap();
        assert_eq!(crate::uname::domainname(), "silo.example");
        let mut buf = [0u8; 32];
        let read = inode.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf[..read], b"silo.example\n");
        assert!(inode.write_at(0, &[b'a'; 65]).is_err());
    }

    /// `: > /proc/sys/kbd` and `echo -n "" > /proc/sys/kbd` arrive as nothing
    /// to set, which is not the same as asking for a layout that does not
    /// exist: a shell that truncates the file before writing would get an
    /// error for the truncation alone.
    #[test]
    fn an_empty_write_to_kbd_is_not_an_unknown_layout() {
        assert!(store_kbd("").is_ok());
        assert!(store_kbd("\n").is_ok());
        assert!(store_kbd("   \n").is_ok());
    }

    /// `echo toggle > /proc/sys/kbd` is the hotkey's whole implementation, and
    /// the name is taken the way a shell writes it -- like the layout names
    /// beside it, which `Layout::from_name` already reads case-insensitively.
    #[test]
    fn toggle_is_taken_however_it_is_typed() {
        let _guard = crate::fs::kbd_layout::LAYOUT_TEST_LOCK.lock();
        let before = crate::fs::kbd_layout::current_name();
        store_kbd("TOGGLE\n").unwrap();
        let after = crate::fs::kbd_layout::current_name();
        assert_ne!(before, after, "«TOGGLE» no ha cambiado la distribucion");
        store_kbd("Toggle").unwrap();
        assert_eq!(crate::fs::kbd_layout::current_name(), before);
    }

    #[test]
    fn writable_kbd_rejects_unknown_layout() {
        let inode = ProcSysWritableINode {
            inode: 998,
            generate: proc_kbd_content,
            store: store_kbd,
        };
        assert!(inode.write_at(0, b"de\n").is_err());
    }

    #[test]
    fn writable_kbd_truncate_then_echo_us() {
        let _guard = crate::fs::kbd_layout::LAYOUT_TEST_LOCK.lock();
        let inode = ProcSysWritableINode {
            inode: 997,
            generate: proc_kbd_content,
            store: store_kbd,
        };
        assert!(inode.resize(0).is_ok());
        assert_eq!(inode.write_at(0, b"us\n").unwrap(), 3);
        assert_eq!(crate::fs::kbd_layout::current_name(), "us");
        assert!(inode.write_at(0, b"es\n").is_ok());
        assert_eq!(crate::fs::kbd_layout::current_name(), "es");
    }
}

/// The numbers of `/proc`, which in this build come from a HAL that answers
/// zero.
///
/// Every function here formats a counter that `kernel_hal` reports as `(0, 0)`
/// on the host, so the suite was blind to all of it: of the mutants tried over
/// `meminfo`, `uptime`, `loadavg`, `/proc/stat` and `/proc/net/route`, sixteen
/// of sixteen lived. Swapping `total - used` for `used - total`, dropping the
/// division by 1024, printing system time in the idle column and the run queue
/// upside down all passed. Taking the counters as arguments is what makes the
/// difference visible at all -- see [`meminfo_text`], [`uptime_text`],
/// [`loadavg_text`], [`cpu_times_text`] and [`route_row`].
#[cfg(test)]
mod proc_numbers_tests {
    use super::*;

    /// The kilobytes on a `/proc/meminfo` line, checking the unit as it goes.
    fn mem_kb(text: &str, key: &str) -> u64 {
        let line = text
            .lines()
            .find(|l| l.starts_with(key))
            .unwrap_or_else(|| panic!("{} en {:?}", key, text));
        let rest = line[key.len()..].trim();
        let (n, unit) = rest.split_once(' ').unwrap_or((rest, ""));
        assert_eq!(unit, "kB", "{:?} no esta en kB", line);
        n.parse().unwrap()
    }

    fn column(line: &str, n: usize) -> &str {
        line.split_whitespace()
            .nth(n)
            .unwrap_or_else(|| panic!("columna {} en {:?}", n, line))
    }

    fn route_fields(row: &str) -> Vec<&str> {
        assert!(row.ends_with('\n'), "una fila es una linea: {:?}", row);
        row.trim_end().split('\t').collect()
    }

    // ---------------- el paginador de todo /proc ----------------

    /// The second `read(2)` has to carry on from where the first stopped.
    ///
    /// This is the whole of `cat /proc/meminfo` on a file bigger than the
    /// buffer, and of a shell's `read` line by line: ignoring the offset
    /// repeats the first chunk for ever, and nothing noticed because a test
    /// reads a `/proc` file in one call.
    #[test]
    fn a_reader_that_comes_back_for_more_gets_the_rest_not_the_start() {
        let whole = b"MemTotal:     16384 kB\nMemFree:      12288 kB\n";
        let mut got = Vec::new();
        let mut offset = 0;
        loop {
            let mut buf = [0u8; 7];
            let n = slice_read_at(whole, offset, &mut buf).unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
            offset += n;
        }
        assert_eq!(got, whole);
    }

    #[test]
    fn a_read_takes_what_is_left_and_not_what_the_buffer_would_hold() {
        let whole = b"0.00 0.00\n";
        let mut buf = [0u8; 64];
        assert_eq!(slice_read_at(whole, 6, &mut buf).unwrap(), 4);
        assert_eq!(&buf[..4], b".00\n");
    }

    #[test]
    fn the_end_of_a_proc_file_is_the_end_however_far_past_it_you_ask() {
        let whole = b"1\n";
        let mut buf = [0u8; 8];
        assert_eq!(slice_read_at(whole, 2, &mut buf).unwrap(), 0);
        assert_eq!(slice_read_at(whole, 3, &mut buf).unwrap(), 0);
        assert_eq!(slice_read_at(whole, usize::MAX, &mut buf).unwrap(), 0);
        // A file with nothing in it is at its end from the first read.
        assert_eq!(slice_read_at(&[], 0, &mut buf).unwrap(), 0);
    }

    /// And the same through a real `/proc/<pid>/stat`, which is the caller
    /// that had its own copy of the rule.
    #[test]
    fn a_pid_file_read_from_the_middle_carries_on_from_there() {
        use crate::process::LinuxProcess;
        use rcore_fs_ramfs::RamFS;

        let proc = Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            9_000_019,
            "pager",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        let inode = ProcPidFileINode {
            pid: 9_000_019,
            kind: ProcPidFileKind::Stat,
        };
        // "9000019 (pager) ..." -- the head of the line is the pid and the
        // name, which do not move between two reads; the counters further
        // along do.
        let line = proc_pid_stat(&proc);
        let head = line.as_bytes();
        let mut buf = [0u8; 7];
        assert_eq!(inode.read_at(8, &mut buf).unwrap(), 7);
        assert_eq!(&buf, &head[8..15]);
        assert_eq!(&buf, b"(pager)");
        // Past the end there is nothing to read, not the start again.
        let mut end = [0u8; 8];
        assert_eq!(inode.read_at(100_000, &mut end).unwrap(), 0);
    }

    /// `/proc/self` is a symlink whose target is read like a file, so the
    /// same rule holds there: a reader that already has the pid asks past the
    /// end and has to be told there is nothing more, or `readlink` never
    /// stops.
    #[test]
    fn proc_self_read_past_its_target_is_the_end() {
        let inode = ProcSelfSymINode { thread: false };
        let mut buf = [0u8; 16];
        let n = inode.read_at(0, &mut buf).unwrap();
        let text = core::str::from_utf8(&buf[..n]).unwrap();
        assert!(text.parse::<u64>().is_ok(), "{:?} no es un pid", text);
        assert_eq!(inode.read_at(n, &mut buf).unwrap(), 0);
    }

    // ---------------- /proc/meminfo ----------------

    #[test]
    fn meminfo_counts_in_kilobytes_and_says_so_on_every_line() {
        let text = meminfo_text(4 * 1024 * 1024, 16 * 1024 * 1024, 0, 0, 0, 0);
        assert_eq!(mem_kb(&text, "MemTotal:"), 16 * 1024);
        assert_eq!(mem_kb(&text, "MemFree:"), 12 * 1024);
        assert_eq!(mem_kb(&text, "MemAvailable:"), 12 * 1024);
        // No swap device: the keys are there, and zero.
        for key in ["SwapCached:", "SwapTotal:", "SwapFree:"] {
            assert_eq!(mem_kb(&text, key), 0, "{}", key);
        }
        // `free` divides by 1024 again to show MiB: bytes printed here are a
        // machine claiming a thousand times the memory it has.
        for line in text.lines() {
            assert!(line.ends_with(" kB"), "{:?}", line);
        }
    }

    #[test]
    fn free_memory_is_what_is_left_of_the_total_not_the_other_way_round() {
        let text = meminfo_text(1024 * 1024, 4 * 1024 * 1024, 0, 0, 0, 0);
        assert_eq!(mem_kb(&text, "MemFree:"), 3 * 1024);
    }

    #[test]
    fn more_used_than_there_is_means_nothing_free_and_not_a_wrap() {
        let text = meminfo_text(8 * 1024 * 1024, 1024 * 1024, 0, 0, 0, 0);
        assert_eq!(mem_kb(&text, "MemFree:"), 0);
        assert_eq!(mem_kb(&text, "MemAvailable:"), 0);
    }

    /// Cache a closed program left behind is used memory that is available:
    /// `Cached:` says how much, and `MemAvailable:` counts it, as on Linux.
    #[test]
    fn a_cache_is_used_but_available() {
        const MIB: usize = 1024 * 1024;
        let text = meminfo_text(6 * MIB, 16 * MIB, 0, 0, 4 * MIB, 0);
        assert_eq!(mem_kb(&text, "MemFree:"), 10 * 1024);
        assert_eq!(mem_kb(&text, "Cached:"), 4 * 1024);
        assert_eq!(mem_kb(&text, "MemAvailable:"), 14 * 1024);
        // A cache that claims more than is in use is clamped to what is used.
        let over = meminfo_text(2 * MIB, 16 * MIB, 0, 0, 9 * MIB, 0);
        assert_eq!(mem_kb(&over, "Cached:"), 2 * 1024);
        assert_eq!(mem_kb(&over, "MemAvailable:"), 16 * 1024);
    }

    /// The kernel's frame reserve is free RAM but not available RAM: user
    /// allocations are refused once free RAM is down to it.
    #[test]
    fn the_kernels_reserve_is_free_but_not_available() {
        const MIB: usize = 1024 * 1024;
        let text = meminfo_text(6 * MIB, 16 * MIB, 0, 0, 4 * MIB, 3 * MIB);
        assert_eq!(mem_kb(&text, "MemFree:"), 10 * 1024);
        assert_eq!(mem_kb(&text, "MemAvailable:"), 11 * 1024);
        // A machine already inside its reserve has only its caches to offer.
        let low = meminfo_text(15 * MIB, 16 * MIB, 0, 0, 2 * MIB, 3 * MIB);
        assert_eq!(mem_kb(&low, "MemFree:"), 1024);
        assert_eq!(mem_kb(&low, "MemAvailable:"), 2 * 1024);
    }

    /// The kernel heap is a separate arena and its lines only make sense when
    /// there is one, so the test is `> 0`: a heap of any size at all is a heap.
    #[test]
    fn the_kernel_heap_lines_are_there_when_there_is_a_heap_and_not_when_there_is_none() {
        let none = meminfo_text(0, 1024 * 1024, 0, 0, 0, 0);
        assert!(!none.contains("KernelHeap"), "{}", none);
        assert!(meminfo_text(0, 0, 0, 1, 0, 0).contains("KernelHeapTotal:"));

        let some = meminfo_text(0, 1024 * 1024, 3 * 1024 * 1024, 8 * 1024 * 1024, 0, 0);
        assert_eq!(mem_kb(&some, "KernelHeapTotal:"), 8 * 1024);
        assert_eq!(mem_kb(&some, "KernelHeapUsed:"), 3 * 1024);
        assert_eq!(mem_kb(&some, "KernelHeapFree:"), 5 * 1024);
    }

    // ---------------- /proc/uptime ----------------

    /// Four CPUs halted for two seconds each is eight seconds idle, as
    /// Linux sums it, even ten seconds after boot.
    #[test]
    fn the_idle_seconds_of_uptime_are_the_sum_over_the_cpus() {
        assert_eq!(uptime_text(10_000_000_000, 8_000_000_000), "10.00 8.00\n");
        assert_eq!(uptime_text(1_000_000_000, 3_000_000_000), "1.00 3.00\n");
    }

    /// `%lu.%02lu`: hundredths are cut, not rounded, in both numbers.
    #[test]
    fn uptime_is_two_numbers_two_truncated_decimals_and_a_newline() {
        assert_eq!(uptime_text(1_234_567_800_000, 0), "1234.56 0.00\n");
        assert_eq!(uptime_text(999_999_999, 5_009_999_999), "0.99 5.00\n");
    }

    // ---------------- /proc/loadavg ----------------

    /// The fourth field is `runnable/total` in that order: `uptime` and every
    /// monitoring agent read the half before the slash as the run queue, so
    /// swapped it turns an idle machine with many threads into a run queue of
    /// hundreds, which is what a pager fires on.
    #[test]
    fn the_run_queue_of_loadavg_comes_before_the_total() {
        let text = loadavg_text([0.5, 1.25, 2.0], 3, 41, 1234);
        assert_eq!(text, "0.50 1.25 2.00 3/41 1234\n");
    }

    /// KoIDs are handed out in increasing order, so the last field is the
    /// biggest live one. The smallest is whatever has been up longest, which
    /// would date every new shell to boot time.
    #[test]
    fn the_last_pid_of_loadavg_is_the_newest_process_not_the_oldest() {
        use crate::process::LinuxProcess;
        use rcore_fs_ramfs::RamFS;

        let _newest = Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            9_000_017,
            "loadavg",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        let text = proc_loadavg_content();
        let last: u64 = column(text.trim_end(), 4).parse().unwrap();
        assert!(last >= 9_000_017, "{:?}", text);
    }

    // ---------------- las lineas de cpu de /proc/stat ----------------

    #[test]
    fn the_cpu_summary_adds_the_columns_up_one_by_one() {
        let text = cpu_times_text(&[(0, (10, 20, 30)), (1, (1, 2, 3))]);
        let summary = text.lines().next().unwrap();
        assert_eq!(column(summary, 0), "cpu");
        assert_eq!(column(summary, 1), "11"); // user
        assert_eq!(column(summary, 3), "22"); // system
        assert_eq!(column(summary, 4), "33"); // idle
    }

    /// `top`, `vmstat` and `mpstat` index into the line by position, so a
    /// column out of place is a busy machine reading as an idle one.
    #[test]
    fn each_cpu_line_puts_its_time_in_the_column_its_readers_index() {
        let text = cpu_times_text(&[(0, (7, 0, 0)), (1, (0, 9, 0)), (2, (0, 0, 11))]);
        let lines: Vec<&str> = text.lines().skip(1).collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(column(lines[0], 0), "cpu0");
        assert_eq!(column(lines[0], 1), "7"); // user
        assert_eq!(column(lines[1], 3), "9"); // system
        assert_eq!(column(lines[2], 4), "11"); // idle
                                               // Name plus the ten counters `top` expects, on every line.
        for line in text.lines() {
            assert_eq!(line.split_whitespace().count(), 11, "{:?}", line);
        }
    }

    /// The row names are the cpus' own logical ids, so a partial SMP bring-up
    /// does not rename the cores it did bring up. With `(0..popcount)` the
    /// online set {0, 1, 3} printed `cpu0 cpu1 cpu2`: CPU 3's time was lost and
    /// CPU 2 — a core that never came online — was reported as a live, idle one.
    #[test]
    fn a_partial_bring_up_names_each_row_after_the_cpu_whose_time_it_carries() {
        let text = cpu_times_text(&[(0, (5, 0, 0)), (1, (6, 0, 0)), (3, (7, 0, 0))]);
        let lines: Vec<&str> = text.lines().skip(1).collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(column(lines[2], 0), "cpu3");
        assert_eq!(column(lines[2], 1), "7");
        // And the summary still adds up every row it printed.
        assert_eq!(column(text.lines().next().unwrap(), 1), "18");
    }

    #[test]
    fn a_machine_that_counted_no_cpus_still_has_its_summary_line() {
        assert_eq!(cpu_times_text(&[]), "cpu  0 0 0 0 0 0 0 0 0 0\n");
    }

    // ---------------- /proc/net/route ----------------

    #[test]
    fn a_route_with_a_gateway_is_the_one_flagged_as_one() {
        let with = route_row("eth0", 0, u32::from_ne_bytes([192, 168, 1, 1]), 0);
        assert_eq!(route_fields(&with)[3], "0003"); // RTF_UP | RTF_GATEWAY
        let without = route_row("eth0", u32::from_ne_bytes([10, 0, 0, 0]), 0, 8);
        assert_eq!(route_fields(&without)[3], "0001"); // RTF_UP
    }

    #[test]
    fn the_mask_of_a_row_is_its_prefix_length_written_out() {
        let slash24 = route_row("eth0", u32::from_ne_bytes([10, 1, 2, 0]), 0, 24);
        assert_eq!(
            route_fields(&slash24)[7],
            alloc::format!("{:08X}", u32::from_ne_bytes([255, 255, 255, 0]))
        );
        let host = route_row("eth0", 0, 0, 32);
        assert_eq!(
            route_fields(&host)[7],
            alloc::format!("{:08X}", u32::from_ne_bytes([255, 255, 255, 255]))
        );
    }

    /// `route -n` reads the table by column, so the default route's `0` has to
    /// be written as eight digits like every other address.
    #[test]
    fn every_address_in_the_table_is_eight_hex_digits() {
        let row = route_row("eth0", 0, 0, 0);
        let fields = route_fields(&row);
        assert_eq!(fields.len(), 11);
        assert_eq!(fields[0], "eth0");
        assert_eq!(fields[1].len(), 8); // destination
        assert_eq!(fields[2].len(), 8); // gateway
        assert_eq!(fields[7].len(), 8); // mask
    }
}

#[cfg(test)]
mod pid_task_dir_tests {
    //! `/proc/<pid>/task` was not there, and chromium's sandbox does not
    //! treat that as a miss: `thread_helpers.cc` `PCHECK`s the `fstatat` of
    //! `self/task/`, so the zygote aborted with "Check failed: . : No such
    //! file or directory (2)" and the browser went on to
    //! "GPU process isn't usable. Goodbye."

    use super::*;
    use crate::process::LinuxProcess;
    use crate::thread::ThreadExt;
    use alloc::string::ToString;
    use rcore_fs_ramfs::RamFS;

    fn a_process(pid: u64, name: &str) -> Arc<Process> {
        Process::create_with_fixed_id_ext(&ROOT_JOB, pid, name, LinuxProcess::new(RamFS::new(), 0))
            .unwrap()
    }

    fn names_of(dir: &dyn INode) -> Vec<String> {
        let mut out = Vec::new();
        let mut id = 0;
        while let Ok(name) = dir.get_entry(id) {
            out.push(name);
            id += 1;
        }
        out
    }

    #[test]
    fn the_pid_directory_lists_and_resolves_task() {
        let proc = a_process(9_100_001, "navegador");
        let dir = ProcPidDirINode { pid: proc.id() };
        assert!(names_of(&dir).contains(&"task".to_string()));
        let task = dir.find("task").unwrap();
        assert_eq!(task.metadata().unwrap().type_, FileType::Dir);
        // And `..` climbs back to the process directory, which is what
        // `fts(3)` walks out through.
        assert_eq!(
            task.find("..").unwrap().metadata().unwrap().inode,
            dir.metadata().unwrap().inode
        );
    }

    /// The number chromium reads: `st_nlink == 3` means "single-threaded"
    /// (`.`, `..` and one thread), so it has to move with the thread count or
    /// every process looks monothreaded to the sandbox.
    #[test]
    fn the_task_directory_counts_its_threads_in_nlinks() {
        let proc = a_process(9_100_002, "hilos");
        let task = ProcPidTaskDirINode { pid: proc.id() };
        // No thread yet: a live process still reports the floor of one, never
        // the 2 that would fail every `CHECK_LE(3, nlink)`.
        assert_eq!(task.metadata().unwrap().nlinks, 3);
        let _first = Thread::create_linux(&proc).unwrap();
        assert_eq!(task.metadata().unwrap().nlinks, 3);
        let _second = Thread::create_linux(&proc).unwrap();
        assert_eq!(task.metadata().unwrap().nlinks, 4);
        let _third = Thread::create_linux(&proc).unwrap();
        assert_eq!(task.metadata().unwrap().nlinks, 5);
    }

    #[test]
    fn the_task_directory_lists_one_entry_per_thread_and_resolves_each() {
        let proc = a_process(9_100_003, "listado");
        let first = Thread::create_linux(&proc).unwrap();
        let second = Thread::create_linux(&proc).unwrap();
        let task = ProcPidTaskDirINode { pid: proc.id() };
        let listed = names_of(&task);
        assert_eq!(listed[0], ".");
        assert_eq!(listed[1], "..");
        let tids: Vec<String> = listed[2..].to_vec();
        assert_eq!(tids.len(), 2);
        for t in [&first, &second] {
            let name = alloc::format!("{}", t.id());
            assert!(tids.contains(&name), "{} no esta en {:?}", name, tids);
            assert_eq!(
                task.find(&name).unwrap().metadata().unwrap().type_,
                FileType::Dir
            );
        }
        // A tid that is not this process's is not found here, however live it
        // is elsewhere: `/proc/<pid>/task` is the threads of THAT process.
        let other = a_process(9_100_004, "ajeno");
        let alien = Thread::create_linux(&other).unwrap();
        let err = |r: Result<Arc<dyn INode>>| r.map(|_| ()).unwrap_err();
        assert_eq!(
            err(task.find(&alloc::format!("{}", alien.id()))),
            FsError::EntryNotFound
        );
        assert_eq!(err(task.find("noesunnumero")), FsError::EntryNotFound);
    }

    #[test]
    fn a_thread_directory_carries_comm_stat_and_status() {
        let proc = a_process(9_100_005, "ficheros");
        let thread = Thread::create_linux(&proc).unwrap();
        let dir = ProcTidDirINode {
            pid: proc.id(),
            tid: thread.id(),
        };
        assert_eq!(
            names_of(&dir),
            alloc::vec![
                ".", "..", "comm", "stat", "status", "fd", "fdinfo", "cwd", "root", "exe", "io",
                "maps", "ns"
            ]
        );
        for name in ["comm", "stat", "status"] {
            let file = dir.find(name).unwrap();
            assert_eq!(file.metadata().unwrap().type_, FileType::File);
            let mut buf = [0u8; 16];
            assert!(file.read_at(0, &mut buf).unwrap() > 0, "{} vacio", name);
        }
        // The descriptors, the working directory, the root and the program
        // are the process's.
        let whose = ProcPidDirINode { pid: proc.id() };
        for name in ["fd", "fdinfo", "cwd", "root", "exe"] {
            let (a, b) = (dir.find(name).unwrap(), whose.find(name).unwrap());
            assert_eq!(
                a.metadata().unwrap().inode,
                b.metadata().unwrap().inode,
                "{}",
                name
            );
            let mut text = [[0u8; 32]; 2];
            let read = [a.read_at(0, &mut text[0]), b.read_at(0, &mut text[1])];
            assert_eq!(read[0], read[1], "{}", name);
            assert_eq!(text[0], text[1], "{}", name);
        }
        // `..` is the task directory, not the process one.
        assert_eq!(
            dir.find("..").unwrap().metadata().unwrap().inode,
            pid_inode(proc.id(), PID_TASK_DIR_SLOT)
        );
    }

    /// `pthread_setname_np` names a thread by writing here, and
    /// `pthread_getname_np` reads it back; both got `ENOENT` before.
    #[test]
    fn comm_is_the_thread_s_own_name_and_writing_it_renames_the_thread() {
        let proc = a_process(9_100_006, "programa");
        let first = Thread::create_linux(&proc).unwrap();
        let second = Thread::create_linux(&proc).unwrap();
        let comm_of = |t: &Arc<Thread>| ProcTidCommINode {
            pid: proc.id(),
            tid: t.id(),
        };
        // A thread that never named itself answers with the process's name.
        let mut buf = [0u8; 64];
        let n = comm_of(&first).read_at(0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"programa\n");

        // The newline `echo name > comm` adds is not part of the name, and
        // the write reports every byte it was handed.
        let written = comm_of(&first).write_at(0, b"renderizador\n").unwrap();
        assert_eq!(written, b"renderizador\n".len());
        assert_eq!(first.lock_linux().comm, "renderizador");
        let n = comm_of(&first).read_at(0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"renderizador\n");
        // And it named THAT thread, not the process or its sibling.
        let n = comm_of(&second).read_at(0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"programa\n");

        // libcuda opens it with `fopen(..., "wb")`, so O_TRUNC comes first:
        // it succeeds and leaves the name for the write that follows.
        comm_of(&first).resize(0).unwrap();
        assert_eq!(first.lock_linux().comm, "renderizador");
    }

    #[test]
    fn a_written_name_is_cut_to_fifteen_bytes_at_the_first_nul_or_newline() {
        use crate::thread::TASK_COMM_LEN;
        assert_eq!(comm_from_written_bytes(b"corto"), "corto");
        assert_eq!(comm_from_written_bytes(b"corto\nbasura"), "corto");
        assert_eq!(comm_from_written_bytes(b"corto\0basura"), "corto");
        // Sixteen bytes: the sixteenth is the NUL the kernel keeps for
        // itself, so fifteen is all that is stored.
        let long = "0123456789abcdefghij";
        assert_eq!(
            comm_from_written_bytes(long.as_bytes()),
            &long[..TASK_COMM_LEN - 1]
        );
        // Fourteen bytes of two-byte characters fit whole and stay whole.
        assert_eq!(comm_from_written_bytes("ñññññññ".as_bytes()), "ñññññññ");
        // Sixteen bytes of them do not: the cut to fifteen lands in the
        // MIDDLE of the eighth character and leaves its lead byte alone. A
        // JVM's `pthread_setname_np` does exactly this -- it cuts a name to
        // fifteen bytes before handing it over -- and `comm` is a `String`,
        // so the orphan byte becomes `?` rather than the refusal Linux never
        // makes.
        let eight = "ññññññññ";
        assert_eq!(eight.len(), 16);
        assert_eq!(comm_from_written_bytes(eight.as_bytes()), "ñññññññ?");
    }

    /// The directory and its files need numbers of their own, clear of the
    /// fixed `/proc` ones and of the whole per-pid range: `cmp`, `tar` and
    /// `[ a -ef b ]` take two files with the same (dev, ino) for one file and
    /// never read the second.
    #[test]
    fn a_thread_s_directory_and_comm_are_distinct_inodes_above_every_pid_one() {
        let pid_max = 4_194_304usize;
        let highest_pid_inode = PID_INODE_BASE + pid_max * PID_INODE_SLOTS;
        let mut seen = Vec::new();
        for tid in [1u64, 2, 1000, 4_194_303] {
            for slot in 0..2 {
                let ino = tid_inode(tid, slot);
                assert!(
                    ino > highest_pid_inode,
                    "tid {} slot {} cae en el rango de pid ({})",
                    tid,
                    slot,
                    ino
                );
                assert!(!seen.contains(&ino), "{} repetido", ino);
                seen.push(ino);
            }
        }
    }

    /// What Copilot caught on the first push: `stat` and `status` under a tid
    /// were the PROCESS's files, inode and all, so every thread reported the
    /// leader's name and state and the CPU time of all of them at once -- the
    /// one question a `task/<tid>` exists to answer could not be asked, and
    /// `cmp`, `tar` and `[ a -ef b ]` took the file for `/proc/<pid>/stat`.
    #[test]
    fn a_thread_s_stat_describes_that_thread_and_not_the_process() {
        let proc = a_process(9_100_007, "programa");
        let leader = Thread::create_linux(&proc).unwrap();
        let worker = Thread::create_linux(&proc).unwrap();
        leader.lock_linux().comm = "principal".into();
        worker.lock_linux().comm = "renderizador".into();

        let stat_of = |t: &Arc<Thread>| -> String {
            let inode = ProcTidFileINode {
                pid: proc.id(),
                tid: t.id(),
                kind: ProcTidFileKind::Stat,
            };
            let mut buf = [0u8; 512];
            let n = inode.read_at(0, &mut buf).unwrap();
            String::from_utf8(buf[..n].to_vec()).unwrap()
        };

        // Field 1 is the TID and field 2 that thread's own name.
        let line = stat_of(&worker);
        assert!(
            line.starts_with(&alloc::format!("{} (renderizador) ", worker.id())),
            "{}",
            line
        );
        assert!(
            stat_of(&leader).starts_with(&alloc::format!("{} (principal) ", leader.id())),
            "{}",
            stat_of(&leader)
        );
        // And the process's own file still names the process.
        assert!(
            proc_pid_stat(&proc).starts_with(&alloc::format!("{} (", proc.id())),
            "{}",
            proc_pid_stat(&proc)
        );
        // Field 20 is the thread-group count, which a thread reports too.
        let fields: Vec<&str> = line
            .rsplit(')')
            .next()
            .unwrap()
            .split_whitespace()
            .collect();
        // The tail starts at field 3, so field 20 is index 17.
        assert_eq!(fields[17], "2");
    }

    #[test]
    fn a_thread_s_status_separates_tgid_from_pid() {
        let proc = a_process(9_100_008, "programa");
        let thread = Thread::create_linux(&proc).unwrap();
        thread.lock_linux().comm = "io-child".into();
        let inode = ProcTidFileINode {
            pid: proc.id(),
            tid: thread.id(),
            kind: ProcTidFileKind::Status,
        };
        let mut buf = [0u8; 512];
        let n = inode.read_at(0, &mut buf).unwrap();
        let text = String::from_utf8(buf[..n].to_vec()).unwrap();
        assert!(text.contains("Name:\tio-child\n"), "{}", text);
        // `Tgid:` is the process and `Pid:` the thread -- which is the whole
        // reason those two lines are separate, and how a reader holding a tid
        // learns which group it is in.
        assert!(
            text.contains(&alloc::format!("Tgid:\t{}\n", proc.id())),
            "{}",
            text
        );
        assert!(
            text.contains(&alloc::format!("Pid:\t{}\n", thread.id())),
            "{}",
            text
        );
    }

    /// Two files that share a (dev, ino) are one file to `cmp`, `diff`, `cp`,
    /// `tar` and `[ a -ef b ]`, which then never read the second.
    #[test]
    fn a_thread_s_files_do_not_alias_the_process_s_or_each_other_s() {
        let proc = a_process(9_100_009, "inodos");
        let first = Thread::create_linux(&proc).unwrap();
        let second = Thread::create_linux(&proc).unwrap();
        let mut inodes = Vec::new();
        for t in [&first, &second] {
            let dir = ProcTidDirINode {
                pid: proc.id(),
                tid: t.id(),
            };
            inodes.push(dir.metadata().unwrap().inode);
            for name in ["comm", "stat", "status"] {
                inodes.push(dir.find(name).unwrap().metadata().unwrap().inode);
            }
        }
        // The process's own directory and files, which these must miss.
        inodes.push(ProcPidDirINode { pid: proc.id() }.metadata().unwrap().inode);
        for kind in [
            ProcPidFileKind::Stat,
            ProcPidFileKind::Status,
            ProcPidFileKind::Comm,
        ] {
            inodes.push(
                ProcPidFileINode {
                    pid: proc.id(),
                    kind,
                }
                .metadata()
                .unwrap()
                .inode,
            );
        }
        inodes.push(pid_inode(proc.id(), PID_TASK_DIR_SLOT));
        let mut sorted = inodes.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), inodes.len(), "inodos repetidos: {:?}", inodes);
    }

    /// A tid that is alive in ANOTHER process is not this directory's thread,
    /// and reading its files through here must not describe it.
    #[test]
    fn a_foreign_tid_is_not_served_under_this_process_s_task() {
        let proc = a_process(9_100_010, "propio");
        let _mine = Thread::create_linux(&proc).unwrap();
        let other = a_process(9_100_011, "ajeno");
        let alien = Thread::create_linux(&other).unwrap();
        for kind in [ProcTidFileKind::Stat, ProcTidFileKind::Status] {
            let inode = ProcTidFileINode {
                pid: proc.id(),
                tid: alien.id(),
                kind,
            };
            let mut buf = [0u8; 64];
            assert_eq!(
                inode.read_at(0, &mut buf).map(|_| ()).unwrap_err(),
                FsError::EntryNotFound
            );
        }
        let comm = ProcTidCommINode {
            pid: proc.id(),
            tid: alien.id(),
        };
        assert_eq!(
            comm.write_at(0, b"intruso").map(|_| ()).unwrap_err(),
            FsError::EntryNotFound
        );
    }

    #[test]
    fn a_dead_process_has_no_task_directory_to_walk() {
        let task = ProcPidTaskDirINode { pid: 9_100_777 };
        let err = |r: Result<Arc<dyn INode>>| r.map(|_| ()).unwrap_err();
        assert_eq!(
            task.metadata().map(|_| ()).unwrap_err(),
            FsError::EntryNotFound
        );
        assert_eq!(err(task.find("1")), FsError::EntryNotFound);
        assert_eq!(err(task.find(".")), FsError::EntryNotFound);
    }
}

#[cfg(test)]
mod sys_fs_inotify_tests;

#[cfg(test)]
mod smaps_tests {
    use super::*;
    use crate::process::LinuxProcess;
    use rcore_fs_ramfs::RamFS;
    use zircon_object::vm::{MMUFlags, VmObject, PAGE_SIZE};

    /// Each `maps` row gets its entry: the sizes in kB in `show_smap`'s
    /// widths, nothing resident before a touch, and `VmFlags` from the
    /// row's protection and ceiling -- a private mapping of no file is
    /// `mr mw me` whatever its protection, never `sh` nor `ms` -- and
    /// `dd` once `MADV_DONTDUMP` marked it.
    #[test]
    fn an_anonymous_row_has_its_sizes_and_flags() {
        let proc = Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            9_100_042,
            "smaps",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        let vmo = VmObject::new_paged(2);
        // Where a real `mmap` puts it, the way `mmap` maps it: see the
        // mapping tests of `status`.
        let at = proc
            .vmar()
            .map_ext(
                Some(0x3_7800_0000),
                vmo,
                0,
                2 * PAGE_SIZE,
                MMUFlags::RXW | MMUFlags::USER,
                MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER,
                false,
                false,
                false,
            )
            .unwrap();
        let entry = |text: &str| -> Vec<String> {
            let head = alloc::format!("{:08x}-", at);
            let mut lines = text.lines().skip_while(|l| !l.starts_with(&head));
            let mut out = alloc::vec![String::from(lines.next().unwrap())];
            for l in lines {
                if l.contains('-') && !l.contains(':') {
                    break;
                }
                out.push(String::from(l));
                if l.starts_with("VmFlags:") {
                    break;
                }
            }
            out
        };
        let rows = entry(&proc_pid_smaps(&proc).unwrap());
        assert!(rows[0].contains(" rw-p "), "{:?}", rows);
        assert!(
            rows.contains(&String::from("Size:                  8 kB")),
            "{:?}",
            rows
        );
        assert!(
            rows.contains(&String::from("Rss:                   0 kB")),
            "{:?}",
            rows
        );
        let flags = rows.last().unwrap();
        assert_eq!(flags, "VmFlags: rd wr mr mw me ac ");
        proc.linux()
            .with_mm_attrs(|a| a.dontdump.set(at, at + PAGE_SIZE, Some(())));
        let rows = entry(&proc_pid_smaps(&proc).unwrap());
        assert_eq!(rows.last().unwrap(), "VmFlags: rd wr mr mw me ac dd ");
        proc.exit(0);
    }
}
