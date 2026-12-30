//! Installing a mode, through the two system calls that do.
//!
//! Fixed pids live in 47_91x here.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use linux_object::process::LinuxProcess;
use linux_object::seccomp::{op, RET_ALLOW, RET_ERRNO, RET_USER_NOTIF};
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

fn a_process(pid: KoID) -> Arc<Process> {
    let linux = LinuxProcess::new(RamFS::new(), 0);
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "seccomp", linux).unwrap()
}

/// `struct sock_fprog` of a native process, over a program it owns.
struct Prog {
    _insns: Box<[Insn]>,
    fprog: Box<[u64; 2]>,
}

impl Prog {
    fn new(insns: &[Insn]) -> Self {
        let insns: Box<[Insn]> = insns.into();
        // What the six bytes of padding after `len` hold is nobody's.
        let len = insns.len() as u64 | 0xdead_beef_0000;
        let fprog = Box::new([len, insns.as_ptr() as u64]);
        Prog {
            _insns: insns,
            fprog,
        }
    }

    fn answering(k: u32) -> Self {
        Prog::new(&[Insn {
            code: op::RET_K,
            jt: 0,
            jf: 0,
            k,
        }])
    }

    fn at(&self) -> usize {
        self.fprog.as_ptr() as usize
    }
}

fn mode(sys: &Syscall<'_>) -> (usize, usize) {
    let t = sys.thread.lock_linux();
    (t.seccomp().mode(), t.seccomp().filters())
}

#[test]
fn a_filter_goes_in_by_either_call_and_they_add_up() {
    on_a_thread(&a_process(47_910), |sys| {
        Box::pin(async move {
            assert_eq!(sys.sys_prctl(PR_GET_SECCOMP, 0, 0, 0, 0), Ok(0));
            let p = Prog::answering(RET_ALLOW);
            assert_eq!(
                sys.sys_prctl(PR_SET_SECCOMP, MODE_FILTER, p.at(), 0, 0),
                Ok(0)
            );
            assert_eq!(sys.sys_seccomp(SET_MODE_FILTER, FLAG_LOG, p.at()), Ok(0));
            assert_eq!(mode(sys), (MODE_FILTER, 2));
            assert_eq!(sys.sys_prctl(PR_GET_SECCOMP, 0, 0, 0, 0), Ok(2));
            assert!(sys.thread.linux_ext().unwrap().seccomp_is_on());
            // And there is no way back, nor sideways.
            assert_eq!(
                sys.sys_prctl(PR_SET_SECCOMP, MODE_STRICT, 0, 0, 0),
                Err(LxError::EINVAL)
            );
            assert_eq!(
                sys.sys_prctl(PR_SET_SECCOMP, 0, 0, 0, 0),
                Err(LxError::EINVAL)
            );
            assert_eq!(mode(sys), (MODE_FILTER, 2));
        })
    });
}

#[test]
fn an_unprivileged_process_promises_no_new_privs_first() {
    // Without this a user puts a filter on a setuid program that answers
    // "done" to the `setuid` with which it was to drop root.
    let proc = a_process(47_911);
    proc.linux()
        .change_capabilities(|caps| {
            caps.effective &= !(1u64 << CAP_SYS_ADMIN);
            Ok(())
        })
        .unwrap();
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let p = Prog::answering(RET_ALLOW);
            let install = || sys.sys_seccomp(SET_MODE_FILTER, 0, p.at());
            assert_eq!(install(), Err(LxError::EACCES));
            assert_eq!(mode(sys), (0, 0));
            assert_eq!(sys.sys_prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), Ok(0));
            assert_eq!(install(), Ok(0));
        })
    });
}

#[test]
fn what_is_refused_installs_nothing() {
    on_a_thread(&a_process(47_912), |sys| {
        Box::pin(async move {
            let ok = Prog::answering(RET_ALLOW);
            let empty = Prog::new(&[]);
            let endless = Prog::new(&[Insn {
                code: op::LD_IMM,
                jt: 0,
                jf: 0,
                k: 0,
            }]);
            const NEW_LISTENER: usize = 1 << 3;
            for (what, op, flags, at, want) in [
                ("no program", SET_MODE_FILTER, 0, 0, LxError::EFAULT),
                ("empty", SET_MODE_FILTER, 0, empty.at(), LxError::EINVAL),
                ("endless", SET_MODE_FILTER, 0, endless.at(), LxError::EINVAL),
                (
                    "a listener",
                    SET_MODE_FILTER,
                    NEW_LISTENER,
                    ok.at(),
                    LxError::EINVAL,
                ),
                ("strict, flags", SET_MODE_STRICT, 1, 0, LxError::EINVAL),
                ("strict, args", SET_MODE_STRICT, 0, ok.at(), LxError::EINVAL),
                ("no such operation", 99, 0, 0, LxError::EINVAL),
            ] {
                assert_eq!(sys.sys_seccomp(op, flags, at), Err(want), "{}", what);
            }
            assert_eq!(mode(sys), (0, 0));
        })
    });
}

#[test]
fn a_libc_can_ask_what_a_filter_may_answer() {
    on_a_thread(&a_process(47_913), |sys| {
        Box::pin(async move {
            let ask = |action: u32| {
                let at = &action as *const u32 as usize;
                sys.sys_seccomp(GET_ACTION_AVAIL, 0, at)
            };
            assert_eq!(ask(RET_ERRNO), Ok(0));
            assert_eq!(ask(RET_USER_NOTIF), Err(LxError::EOPNOTSUPP));
            assert_eq!(ask(0x1234_0000), Err(LxError::EOPNOTSUPP));
        })
    });
}

#[test]
fn tsync_puts_every_thread_in_or_none() {
    let proc = a_process(47_914);
    let it = proc.clone();
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let free = Thread::create_linux(&it).unwrap();
            let p = Prog::answering(RET_ALLOW);
            let tsync = |flags| sys.sys_seccomp(SET_MODE_FILTER, FLAG_TSYNC | flags, p.at());
            assert_eq!(tsync(0), Ok(0));
            assert!(free.linux_ext().unwrap().seccomp_is_on());
            assert_eq!(free.lock_linux().seccomp().filters(), 1);

            // A thread with a filter of its own has one that would be lost.
            let own = Filter::new(
                alloc::vec![Insn {
                    code: op::RET_K,
                    jt: 0,
                    jf: 0,
                    k: RET_ALLOW,
                }],
                None,
                Charge::none(),
            )
            .unwrap();
            free.lock_linux().set_seccomp(Seccomp::Filter(own));
            assert_eq!(tsync(0), Ok(free.id() as usize), "its tid, and not 0");
            assert_eq!(tsync(FLAG_TSYNC_ESRCH), Err(LxError::ESRCH));
            assert_eq!(mode(sys), (MODE_FILTER, 1), "nobody changed");
            // Unless that thread is on its way out (`PF_EXITING`): a leader
            // that called `pthread_exit` is still listed when the sibling
            // its exit woke tries to sync (`tsync_vs_dead_thread_leader`).
            free.lock_linux().set_exiting();
            assert_eq!(tsync(0), Ok(0), "an exiting thread does not block it");
            assert_eq!(mode(sys), (MODE_FILTER, 2));

            // A thread made while its creator was being synced: it copied
            // the old mode, and takes the new one once it is in the list.
            let late = Thread::create_linux(&it).unwrap();
            assert!(!late.linux_ext().unwrap().seccomp_is_on());
            it.linux().give_seccomp(sys.thread, &late);
            assert_eq!(late.lock_linux().seccomp().filters(), 2);

            free.terminate_abandoned();
            late.terminate_abandoned();
        })
    });
}

/// The same program from a 32-bit process, whose `struct sock_fprog` is
/// eight bytes with the pointer at 4.
#[test]
#[cfg(target_arch = "x86_64")]
fn a_32_bit_process_s_program_is_found_where_it_put_it() {
    let proc = a_process(47_915);
    proc.linux().set_abi(linux_object::process::Abi::Linux32);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            // The pointer does not fit: what is asked is that the second
            // word is the one read, and an address with nothing at it is
            // `EFAULT`, where the native reading would take eight bytes.
            let fprog: [u32; 4] = [1, 0x10, 0, 0];
            assert_eq!(sys.read_sock_fprog(fprog.as_ptr() as usize), Ok((1, 0x10)));
        })
    });
}
