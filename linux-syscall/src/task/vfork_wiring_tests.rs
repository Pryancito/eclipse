//! `vfork(2)` and the fork-like `clone(2)`, called by their own numbers: the
//! wait that is the whole point of a `vfork`, and the one bit that decides
//! whether the child runs in its parent's address space or in a copy of it.
//!
//! `vfork_impl` was 13 of its lines at zero and `fork_impl` one: nothing had
//! ever asked this kernel for a `vfork`. `clone_refusal_tests` covers which
//! flag words are refused, and `clone_shares_without_thread` is a pure
//! helper with its own tests, but no test had ever let a fork-like clone
//! through to the end, so nothing said what the two accepted shapes --
//! `CLONE_VFORK|CLONE_VM|SIGCHLD`, which is `vfork(2)` and every libc's
//! `posix_spawn`, and `CLONE_VFORK|SIGCHLD`, which is not -- actually do
//! differently.
//!
//! What makes this testable at all is that the child's one thread has no
//! call registered with `on_a_thread`, so it ends as soon as it is started.
//! That is exactly the state a `vfork` waits for, so the parent's wait is
//! satisfied by the bench rather than hanging in it; if the wait were ever
//! wired to something that does not fire, these tests would time out and
//! say so instead of blocking the suite.
//!
//! It is also the limit of what they can see. The child is gone by the time
//! the parent gets its pid, so there is no child object left to ask which
//! address space it was given, and a child that never runs a user
//! instruction writes nothing into the one it shares. So `CLONE_VM` is
//! exercised on both sides here but not DISCRIMINATED: what the two shapes
//! do differently needs a child that runs, which is QEMU's job.
//!
//! Fixed pids live in 48_5xx.

use super::*;
use crate::on_a_thread::{hold_children_of, on_a_thread, watch_children_of, WatchedChildren};
use alloc::boxed::Box;
use linux_object::process::ProcessExt;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

const EINVAL: isize = -(LxError::EINVAL as isize);

/// `<linux/sched.h>`, written out rather than read back from this kernel's
/// own `CloneFlags`: a bit that drifted would still match itself, and the
/// only thing that would break is the libc that sends the number.
const CLONE_VM: usize = 1 << 8;
/// See [`CLONE_VM`].
const CLONE_VFORK: usize = 1 << 14;
/// See [`CLONE_VM`].
const CLONE_THREAD: usize = 1 << 16;
/// `SIGCHLD`, which a fork-like clone names as the child's exit signal.
const SIGCHLD: usize = 17;

fn a_process(pid: KoID, name: &str) -> Arc<Process> {
    let proc =
        Process::create_with_fixed_id_ext(&ROOT_JOB, pid, name, LinuxProcess::new(RamFS::new(), 0))
            .unwrap();
    Thread::create_linux(&proc).unwrap();
    proc
}

async fn by_number(sys: &Syscall<'_>, num: Sys, args: [usize; 6]) -> isize {
    let mut own = Syscall {
        thread: sys.thread,
        thread_fn: sys.thread_fn,
        syscall_entry: sys.syscall_entry,
    };
    own.syscall(num as u32, args).await
}

async fn vfork(sys: &Syscall<'_>) -> isize {
    by_number(sys, Sys::VFORK, [0; 6]).await
}

async fn fork(sys: &Syscall<'_>) -> isize {
    by_number(sys, Sys::FORK, [0; 6]).await
}

async fn clone(sys: &Syscall<'_>, flags: usize) -> isize {
    by_number(sys, Sys::CLONE, [flags, 0, 0, 0, 0, 0]).await
}

/// `waitpid(pid, &status, 0)`: blocks until child `pid` is waitable, reaps
/// it, and answers with its pid and its wait status.
async fn reap(sys: &Syscall<'_>, pid: isize) -> (isize, i32) {
    let mut status: i32 = -1;
    let at = &mut status as *mut i32 as usize;
    let got = by_number(sys, Sys::WAIT4, [pid as usize, at, 0, 0, 0, 0]).await;
    (got, status)
}

/// A vfork-like call made from `sys`, and what Linux promises once it is
/// back: the child got as far as ending (`ended`, the mark it leaves just
/// before its thread goes), and a blocking `waitpid` then collects it with
/// the status of a plain `exit(0)` -- its thread just ends, which is how
/// every child in this bench ends.
///
/// NOT that the child is already waitable. Linux completes `vfork_done` in
/// `mm_release`, on the child's way out but before `exit_notify` makes it a
/// zombie, so a `waitpid(pid, WNOHANG)` made right after `vfork` may answer
/// 0. This bench used to ask exactly that and failed a few runs in a
/// hundred.
struct VforkAnswer {
    pid: isize,
    ended: bool,
    reaped: isize,
    status: i32,
}

async fn vfork_and_reap(
    sys: &Syscall<'_>,
    children: &WatchedChildren,
    call: impl core::future::Future<Output = isize>,
) -> VforkAnswer {
    let pid = call.await;
    let ended = pid > 0 && children.take_ended(pid as KoID);
    let (reaped, status) = if pid > 0 {
        reap(sys, pid).await
    } else {
        (0, -1)
    };
    VforkAnswer {
        pid,
        ended,
        reaped,
        status,
    }
}

impl VforkAnswer {
    /// Assert all of it, saying `what` was asked for.
    fn assert_waited(&self, what: &str) {
        assert!(self.pid > 0, "{} answered {}", what, self.pid);
        assert!(
            self.ended,
            "{} came back before its child had ended: it did not wait",
            what
        );
        assert_eq!(
            self.reaped, self.pid,
            "waitpid did not collect the child {} made",
            what
        );
        assert_eq!(
            self.status, 0,
            "the child {} made was not collected as an exit(0)",
            what
        );
    }
}

/// The name of child `pid`, asked while the call that forked it is still
/// running. The child is in its parent's job only until its own thread
/// ends, so its parent's children have to be held
/// ([`hold_children_of`]) for this to find it.
fn name_of(proc: &Arc<Process>, pid: isize) -> alloc::string::String {
    proc.job()
        .find_process(pid as KoID)
        .unwrap_or_else(|| panic!("no process {} in the job", pid))
        .name()
}

/// `vfork(2)` comes back with the child's pid and only once the child is
/// gone: that wait is the whole contract of the call, and the reason a
/// `posix_spawn` can read the child's errno out of the shared page
/// afterwards.
///
/// What says the wait happened is the mark the child leaves as it ends
/// ([`watch_children_of`]), which is there when the pid arrives; and the
/// child is then collected by a blocking `waitpid`. See [`VforkAnswer`] for
/// why "already waitable" is not the question.
///
/// The pids are not compared with each other: collecting one hands it
/// straight back to the allocator, so the next fork here is given the very
/// same number, and that is correct -- a pid is free the moment its zombie
/// is reaped.
#[test]
fn a_vfork_comes_back_only_once_the_child_is_gone() {
    let parent = a_process(48_500, "vforker");
    let children = watch_children_of(&parent);
    let (vforked, forked) = on_a_thread(&parent, move |sys| {
        Box::pin(async move {
            let vforked = vfork_and_reap(sys, &children, vfork(sys)).await;
            let forked = fork(sys).await;
            (vforked, forked)
        })
    });
    vforked.assert_waited("vfork");
    assert!(forked > 0, "fork answered {}", forked);
    parent.exit(0);
}

/// The three shapes of a fork-like `clone` that this kernel accepts, and
/// what each of them promises: `SIGCHLD` alone is a plain `fork` and waits
/// for nothing; `CLONE_VFORK|SIGCHLD` waits, with a copied address space;
/// and `CLONE_VFORK|CLONE_VM|SIGCHLD` waits too, which is `vfork(2)` itself
/// and every libc's `posix_spawn`.
///
/// The two that carry `CLONE_VFORK` both come back with their child already
/// ended, which is the half of `CLONE_VM`'s branch this bench can see;
/// which address space the child got it cannot, as the module comment says.
#[test]
fn the_two_vfork_shapes_both_wait_and_the_plain_fork_does_not() {
    let parent = a_process(48_501, "shapes");
    let children = watch_children_of(&parent);
    let (copied, shared, plain) = on_a_thread(&parent, move |sys| {
        Box::pin(async move {
            let copied = vfork_and_reap(sys, &children, clone(sys, CLONE_VFORK | SIGCHLD)).await;
            let shared =
                vfork_and_reap(sys, &children, clone(sys, CLONE_VFORK | CLONE_VM | SIGCHLD)).await;
            let plain = clone(sys, SIGCHLD).await;
            (copied, shared, plain)
        })
    });
    copied.assert_waited("CLONE_VFORK|SIGCHLD");
    shared.assert_waited("CLONE_VFORK|CLONE_VM|SIGCHLD");
    assert!(plain > 0, "SIGCHLD alone answered {}", plain);
    parent.exit(0);
}

/// `CLONE_VM` on its own, with no `CLONE_THREAD` to make it a thread and no
/// `CLONE_VFORK` to make it a `vfork`, is a process in its parent's memory,
/// with neither of them suspended: gVisor's `CloneAndExit`, stress-ng's
/// `vm-rw`. It is made, as is the same bit with `CLONE_VFORK`; shared signal
/// handlers without it are not (`copy_process`).
#[test]
fn clone_vm_without_a_thread_or_a_vfork_makes_a_sharing_child() {
    const CLONE_SIGHAND: usize = 1 << 11;
    let parent = a_process(48_503, "lonevm");
    let (alone, with_vfork, sighand_alone) = on_a_thread(&parent, move |sys| {
        Box::pin(async move {
            let alone = clone(sys, CLONE_VM | SIGCHLD).await;
            let with_vfork = clone(sys, CLONE_VM | CLONE_VFORK | SIGCHLD).await;
            let sighand_alone = clone(sys, CLONE_SIGHAND | SIGCHLD).await;
            (alone, with_vfork, sighand_alone)
        })
    });
    assert!(alone > 0, "a process in its parent's memory: {}", alone);
    assert!(
        with_vfork > 0,
        "the same bit with CLONE_VFORK is a vfork: {}",
        with_vfork
    );
    assert_eq!(
        sighand_alone, EINVAL,
        "handlers whose addresses mean nothing"
    );
    parent.exit(0);
}

/// A forked child is named after the image its parent is running, as
/// `/proc/<pid>/comm` reports it, and after only its last component: that
/// name is what `ps` prints for a child that has not exec'd yet.
///
/// A parent with no image to name leaves the child with NO name: the name
/// the parent was created with is not carried over, so `ps` would print an
/// empty `comm` for it. In a running system every process has an image, so
/// the case does not arise there; it is written down here because it is what
/// the code does and nothing said so.
#[test]
fn a_forked_child_is_named_after_the_image_its_parent_runs() {
    let named = a_process(48_504, "placeholder");
    named.linux().set_execute_path("/usr/bin/busybox");
    let nameless = a_process(48_505, "placeholder");
    // Without this the child's thread ends as soon as it starts, and the
    // child leaves the job while `name_of` is looking for it: "no process N
    // in the job" in 5 to 17 runs of a hundred.
    let held = (hold_children_of(&named), hold_children_of(&nameless));

    let from_the_path = on_a_thread(&named, move |sys| {
        Box::pin(async move {
            let pid = fork(sys).await;
            assert!(pid > 0, "fork answered {}", pid);
            name_of(sys.zircon_process(), pid)
        })
    });
    let with_no_path = on_a_thread(&nameless, move |sys| {
        Box::pin(async move {
            let pid = fork(sys).await;
            assert!(pid > 0, "fork answered {}", pid);
            name_of(sys.zircon_process(), pid)
        })
    });

    assert_eq!(
        from_the_path, "busybox",
        "the last component of the image, not the whole path"
    );
    assert_eq!(
        with_no_path, "",
        "a fork names the child after the image, and there is none"
    );
    drop(held);
    named.exit(0);
    nameless.exit(0);
}

/// A fork-like `clone` whose flag word also asks for a thread's shape is
/// refused: `CLONE_THREAD` needs `CLONE_SIGHAND`, which needs `CLONE_VM`,
/// and a word that names the first without the others is `EINVAL` rather
/// than a process pretending to be a thread.
#[test]
fn a_thread_without_the_flags_a_thread_needs_is_refused() {
    let parent = a_process(48_506, "halfthread");
    let got = on_a_thread(&parent, move |sys| {
        Box::pin(async move {
            [
                clone(sys, CLONE_THREAD).await,
                clone(sys, CLONE_THREAD | CLONE_VM).await,
            ]
        })
    });
    assert_eq!(
        got, [EINVAL; 2],
        "a thread needs CLONE_SIGHAND and CLONE_VM, both"
    );
    parent.exit(0);
}
