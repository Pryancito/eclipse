//! Sizes, numbers and flags at their edges, made by number through the
//! dispatcher the way a program makes them: futex, signal actions and
//! masks, the alternate stack, kill/tgkill, CPU affinity, the robust list,
//! memory policy and `process_vm_readv`. Each refusal is the errno Linux
//! answers, and none of them may reach memory the call was not given.
//!
//! Fixed pids live in 63_81x here.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use linux_object::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, ROOT_JOB};

fn e(err: LxError) -> isize {
    -(err as isize)
}

async fn call(sys: &Syscall<'_>, which: Sys, args: [usize; 6]) -> isize {
    let mut own = Syscall {
        thread: sys.thread,
        thread_fn: sys.thread_fn,
        syscall_entry: sys.syscall_entry,
    };
    own.syscall(which as u32, args).await
}

fn a_process(pid: KoID) -> Arc<Process> {
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "sizes", LinuxProcess::new(RamFS::new(), 0))
        .unwrap()
}

const FUTEX_WAIT: usize = 0;
const FUTEX_PRIVATE: usize = 128;

#[test]
fn futex_edges() {
    let proc = a_process(63_810);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let word = [7u32; 2];
            let at = word.as_ptr() as usize;
            let bad_ts = [0i64, 1_000_000_000];
            let ts = bad_ts.as_ptr() as usize;
            let w = |a: usize, v: usize, t: usize| [a, FUTEX_WAIT | FUTEX_PRIVATE, v, t, 0, 0];
            assert_eq!(
                call(sys, Sys::FUTEX, w(at + 1, 7, 0)).await,
                e(LxError::EINVAL),
                "off a word"
            );
            assert_eq!(
                call(sys, Sys::FUTEX, w(0, 7, 0)).await,
                e(LxError::EFAULT),
                "NULL"
            );
            assert_eq!(
                call(sys, Sys::FUTEX, w(at, 8, 0)).await,
                e(LxError::EAGAIN),
                "not the value"
            );
            assert_eq!(
                call(sys, Sys::FUTEX, w(at, 7, ts)).await,
                e(LxError::EINVAL),
                "tv_nsec 1e9"
            );
            assert_eq!(
                call(sys, Sys::FUTEX, [at, 99 | FUTEX_PRIVATE, 0, 0, 0, 0]).await,
                e(LxError::ENOSYS),
                "an op nobody has"
            );
        })
    });
}

#[test]
fn signal_edges() {
    let proc = a_process(63_811);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let act = [0usize; 4];
            let a = act.as_ptr() as usize;
            let mut old = [0usize; 4];
            let o = old.as_mut_ptr() as usize;
            let sa = |sig: usize, act: usize, size: usize| [sig, act, o, size, 0, 0];
            for sig in [0, 65, usize::MAX] {
                assert_eq!(
                    call(sys, Sys::RT_SIGACTION, sa(sig, a, 8)).await,
                    e(LxError::EINVAL),
                    "{}",
                    sig
                );
            }
            assert_eq!(
                call(sys, Sys::RT_SIGACTION, sa(9, a, 8)).await,
                e(LxError::EINVAL),
                "set SIGKILL"
            );
            assert_eq!(
                call(sys, Sys::RT_SIGACTION, sa(9, 0, 8)).await,
                0,
                "read SIGKILL"
            );
            assert_eq!(
                call(sys, Sys::RT_SIGACTION, sa(10, a, 4)).await,
                e(LxError::EINVAL),
                "sigsetsize"
            );

            let set = [0u64; 2];
            let s = set.as_ptr() as usize;
            let pm = |how: usize, set: usize, size: usize| [how, set, 0, size, 0, 0];
            assert_eq!(
                call(sys, Sys::RT_SIGPROCMASK, pm(3, s, 8)).await,
                e(LxError::EINVAL),
                "how 3"
            );
            assert_eq!(
                call(sys, Sys::RT_SIGPROCMASK, pm(3, 0, 8)).await,
                0,
                "how unread without a set"
            );
            assert_eq!(
                call(sys, Sys::RT_SIGPROCMASK, pm(0, s, 16)).await,
                e(LxError::EINVAL),
                "sigsetsize"
            );

            let me = sys.zircon_process().id() as usize;
            assert_eq!(
                call(sys, Sys::KILL, [me, 65, 0, 0, 0, 0]).await,
                e(LxError::EINVAL)
            );
            assert_eq!(
                call(sys, Sys::KILL, [me, usize::MAX, 0, 0, 0, 0]).await,
                e(LxError::EINVAL)
            );
            assert_eq!(
                call(sys, Sys::KILL, [me, 0, 0, 0, 0, 0]).await,
                0,
                "signal 0 asks only"
            );
            assert_eq!(
                call(sys, Sys::TGKILL, [0, me, 0, 0, 0, 0]).await,
                e(LxError::EINVAL),
                "tgid 0"
            );
            assert_eq!(
                call(sys, Sys::TGKILL, [me, usize::MAX, 0, 0, 0, 0]).await,
                e(LxError::EINVAL),
                "tid -1"
            );

            // `stack_t` is { ss_sp, ss_flags (int), ss_size }.
            let small = [0x1000usize, 0, 16];
            let odd = [0x1000usize, 8, 1 << 16];
            let off = [0usize, 2, 0];
            let st = |p: &[usize; 3]| [p.as_ptr() as usize, 0, 0, 0, 0, 0];
            assert_eq!(
                call(sys, Sys::SIGALTSTACK, st(&small)).await,
                e(LxError::ENOMEM),
                "below MINSIGSTKSZ"
            );
            assert_eq!(
                call(sys, Sys::SIGALTSTACK, st(&odd)).await,
                e(LxError::EINVAL),
                "an unknown flag"
            );
            assert_eq!(
                call(sys, Sys::SIGALTSTACK, st(&off)).await,
                0,
                "SS_DISABLE takes any size"
            );
        })
    });
}

#[test]
fn affinity_robust_list_mempolicy_and_process_vm_edges() {
    let proc = a_process(63_812);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut mask = [0u8; 64];
            let m = mask.as_mut_ptr() as usize;
            let ga = |len: usize| [0, len, m, 0, 0, 0];
            assert_eq!(
                call(sys, Sys::SCHED_GETAFFINITY, ga(12)).await,
                e(LxError::EINVAL),
                "not whole words"
            );
            assert!(
                call(sys, Sys::SCHED_GETAFFINITY, ga(64)).await > 0,
                "a roomy mask"
            );
            let none = [0u8; 8];
            assert_eq!(
                call(
                    sys,
                    Sys::SCHED_SETAFFINITY,
                    [0, 8, none.as_ptr() as usize, 0, 0, 0]
                )
                .await,
                e(LxError::EINVAL),
                "no CPU at all"
            );

            // `robust_list_head` { list.next, futex_offset, list_op_pending }:
            // an empty list points at itself. The one registered below is
            // taken back before the thread ends, whose exit walks it: on the
            // host it is this future's own memory, gone by then.
            let mut head = [0usize; 3];
            head[0] = head.as_ptr() as usize;
            let h = head.as_ptr() as usize;
            assert_eq!(
                call(sys, Sys::SET_ROBUST_LIST, [h, 0, 0, 0, 0, 0]).await,
                e(LxError::EINVAL)
            );
            assert_eq!(
                call(sys, Sys::SET_ROBUST_LIST, [h, usize::MAX, 0, 0, 0, 0]).await,
                e(LxError::EINVAL)
            );
            assert_eq!(
                call(sys, Sys::SET_ROBUST_LIST, [h, 24, 0, 0, 0, 0]).await,
                0
            );
            assert_eq!(
                call(sys, Sys::SET_ROBUST_LIST, [0, 24, 0, 0, 0, 0]).await,
                0,
                "no list at all"
            );

            let nodes = [1u64; 2];
            let n = nodes.as_ptr() as usize;
            assert_eq!(
                call(sys, Sys::SET_MEMPOLICY, [99, n, 64, 0, 0, 0]).await,
                e(LxError::EINVAL),
                "mode 99"
            );
            assert_eq!(
                call(sys, Sys::SET_MEMPOLICY, [1, n, usize::MAX, 0, 0, 0]).await,
                e(LxError::EINVAL),
                "maxnode past a page of bits"
            );
            let mut pol = 0i32;
            let p = &mut pol as *mut i32 as usize;
            // `copy_nodes_to_user`: more than a page past the kernel's mask
            // is EINVAL; a maxnode whose `ALIGN(maxnode - 1, 64)` wraps to 0
            // copies nothing, as in C.
            assert_eq!(
                call(sys, Sys::GET_MEMPOLICY, [p, m, 1 << 20, 0, 0, 0]).await,
                e(LxError::EINVAL),
                "maxnode past a page"
            );
            assert_eq!(
                call(sys, Sys::GET_MEMPOLICY, [p, m, usize::MAX, 0, 0, 0]).await,
                0
            );

            let mut buf = [0u8; 8];
            let iov = [buf.as_mut_ptr() as usize, buf.len()];
            let v = iov.as_ptr() as usize;
            let me = sys.zircon_process().id() as usize;
            let rv = |pid: usize, l: usize, r: usize, f: usize| [pid, v, l, v, r, f];
            assert_eq!(
                call(sys, Sys::PROCESS_VM_READV, rv(me, 1025, 1, 0)).await,
                e(LxError::EINVAL),
                "past IOV_MAX"
            );
            assert_eq!(
                call(sys, Sys::PROCESS_VM_READV, rv(me, 1, 1, 1)).await,
                e(LxError::EINVAL),
                "a flag"
            );
            assert_eq!(
                call(sys, Sys::PROCESS_VM_READV, rv(me, 0, 0, 0)).await,
                0,
                "nothing to move"
            );
            assert_eq!(
                call(sys, Sys::PROCESS_VM_READV, rv(63_819, 1, 1, 0)).await,
                e(LxError::ESRCH),
                "nobody"
            );
        })
    });
}
