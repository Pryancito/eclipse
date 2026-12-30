//! `call_usermodehelper` for a `|` core pattern: the program the kernel
//! starts with the core on its standard input (`umh_coredump_setup`).
//!
//! Linux runs it as a child of `kthreadd`, as root, in the initial
//! namespaces. Here it is a child of init, forked from init and then
//! exec'd at once, which gives it the same: init's credentials,
//! namespaces and root. Of init's files it keeps none: fd 0 is the read
//! end of the pipe and, with `%F`, fd 3 a pidfd of the dying process.

use alloc::{boxed::Box, collections::BTreeMap, string::String, sync::Arc, vec::Vec};
use core::{future::Future, pin::Pin};
use linux_object::fs::{File, FileDesc, FileLike, OpenFlags, PidFd, Pipe};
use linux_object::process::{find_process, ProcessExt, RLimit, INIT_PID};
use linux_object::thread::{LinuxThread, TaskReservation, ThreadExt};
use zircon_object::{
    object::{KernelObject, KoID},
    task::{CurrentThread, Process, Thread},
};

/// The `argv` each helper thread is to exec, until it runs.
static PENDING: lock::Mutex<BTreeMap<KoID, Vec<String>>> = lock::Mutex::new(BTreeMap::new());

/// `RLIMIT_CORE`: a helper that crashes in turn dumps nothing (`1` is
/// what the pipe branch refuses).
const RLIMIT_CORE: usize = 4;

/// Start the helper `argv` names. The write end of its standard input and
/// the helper itself, or `None` when it could not be made.
pub fn start(
    argv: Vec<String>,
    pidfd_of: Option<&Arc<Process>>,
) -> Option<(Arc<dyn FileLike>, Arc<Process>)> {
    let init = find_process(INIT_PID)?;
    let mut reserved = TaskReservation::none();
    let child = Process::fork_reserved(&init, false, None, &mut reserved).ok()?;
    let lp = child.linux();
    lp.close_range(0.into(), FileDesc::from(i32::MAX));
    let (read, write) = Pipe::create_pair_for(0, 0);
    let name = read.link_name();
    let read = File::new(Arc::new(read), OpenFlags::RDONLY, name.clone());
    let write: Arc<dyn FileLike> = File::new(Arc::new(write), OpenFlags::WRONLY, name);
    let set_up = (|| {
        lp.add_file_at(0.into(), read).ok()?;
        if let Some(dying) = pidfd_of {
            lp.add_file_at(3.into(), PidFd::new(dying.clone(), OpenFlags::empty()))
                .ok()?;
        }
        let one = RLimit { cur: 1, max: 1 };
        lp.rlimit(RLIMIT_CORE, Some(one), true).ok()?;
        lp.set_exit_signal(linux_object::signal::Signal::SIGCHLD as u8);
        let thread =
            Thread::create_linux_reserved(&child, LinuxThread::initial(), &mut reserved).ok()?;
        PENDING.lock().insert(thread.id(), argv);
        if thread.start(helper_fn).is_err() {
            PENDING.lock().remove(&thread.id());
            return None;
        }
        Some(())
    })();
    if set_up.is_none() {
        child.exit(127);
        return None;
    }
    Some((write, child))
}

fn helper_fn(thread: CurrentThread) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
    Box::pin(async move {
        let argv = PENDING.lock().remove(&thread.id()).unwrap_or_default();
        let envs = ["HOME=/", "TERM=linux", "PATH=/sbin:/bin:/usr/sbin:/usr/bin"]
            .iter()
            .map(|s| String::from(*s))
            .collect();
        let path = argv.first().cloned().unwrap_or_default();
        let execd = {
            let mut syscall = linux_syscall::Syscall {
                thread: &thread,
                thread_fn: super::super::thread_fn,
                syscall_entry: kernel_hal::context::syscall_entry as *const () as usize,
            };
            let arrays = linux_syscall::ExecArrays::Kernel(argv, envs);
            syscall.exec_path(FileDesc::CWD, &path, arrays, 0).await
        };
        if let Err(e) = execd {
            warn!("[coredump] helper {:?} did not start: {:?}", path, e);
            thread.proc().exit(127);
            return;
        }
        super::super::run_user(thread).await
    })
}
