//! Installing a mode, through the two system calls that do.
//!
//! Fixed pids live in 47_91x here.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use core::convert::TryInto;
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
            for (what, op, flags, at, want) in [
                ("no program", SET_MODE_FILTER, 0, 0, LxError::EFAULT),
                ("empty", SET_MODE_FILTER, 0, empty.at(), LxError::EINVAL),
                ("endless", SET_MODE_FILTER, 0, endless.at(), LxError::EINVAL),
                (
                    "a listener and a tid could not be told apart",
                    SET_MODE_FILTER,
                    FLAG_NEW_LISTENER | FLAG_TSYNC,
                    ok.at(),
                    LxError::EINVAL,
                ),
                (
                    "killable, with nobody to wait for",
                    SET_MODE_FILTER,
                    FLAG_WAIT_KILLABLE_RECV,
                    ok.at(),
                    LxError::EINVAL,
                ),
                (
                    "restart, with nobody to wait for",
                    SET_MODE_FILTER,
                    FLAG_RESTART_BEFORE_RECV,
                    ok.at(),
                    LxError::EINVAL,
                ),
                (
                    "an unknown flag",
                    SET_MODE_FILTER,
                    1 << 7,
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
            assert_eq!(ask(RET_USER_NOTIF), Ok(0));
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

            // A thread made while its creator was being synced: it copied
            // the old mode, and takes the new one once it is in the list.
            let late = Thread::create_linux(&it).unwrap();
            assert!(!late.linux_ext().unwrap().seccomp_is_on());
            it.linux().give_seccomp(sys.thread, &late);
            assert_eq!(late.lock_linux().seccomp().filters(), 1);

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

/// `detect_seccomp_filter_flags`: every flag this kernel has is taken (and
/// the missing program is then `EFAULT`), alone and all together.
#[test]
fn every_flag_is_known() {
    on_a_thread(&a_process(47_916), |sys| {
        Box::pin(async move {
            let known = [
                FLAG_TSYNC,
                FLAG_LOG,
                FLAG_SPEC_ALLOW,
                FLAG_NEW_LISTENER,
                FLAG_TSYNC_ESRCH,
            ];
            for f in known {
                assert_eq!(
                    sys.sys_seccomp(SET_MODE_FILTER, f, 0),
                    Err(LxError::EFAULT),
                    "{f:#x}"
                );
            }
            let all = known.iter().fold(0, |a, f| a | f);
            for one in [FLAG_TSYNC, FLAG_NEW_LISTENER] {
                let f = all & !(FLAG_TSYNC | FLAG_NEW_LISTENER) | one;
                assert_eq!(
                    sys.sys_seccomp(SET_MODE_FILTER, f, 0),
                    Err(LxError::EFAULT),
                    "{f:#x}"
                );
            }
        })
    });
}

#[test]
fn the_sizes_of_the_notification_structs() {
    on_a_thread(&a_process(47_917), |sys| {
        Box::pin(async move {
            let mut sizes = [0u16; 3];
            let at = sizes.as_mut_ptr() as usize;
            assert_eq!(sys.sys_seccomp(GET_NOTIF_SIZES, 0, at), Ok(0));
            assert_eq!(sizes, [80, 24, 64]);
            assert_eq!(
                sys.sys_seccomp(GET_NOTIF_SIZES, 1, at),
                Err(LxError::EINVAL)
            );
        })
    });
}

/// The listener `fd` names.
fn listener(sys: &Syscall<'_>, fd: usize) -> Arc<Listener> {
    sys.linux_process()
        .get_file_like(fd.into())
        .unwrap()
        .downcast_arc::<Listener>()
        .ok()
        .unwrap()
}

#[test]
fn a_new_listener_is_a_close_on_exec_descriptor_and_the_only_one() {
    on_a_thread(&a_process(47_918), |sys| {
        Box::pin(async move {
            assert_eq!(sys.sys_prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), Ok(0));
            let p = Prog::answering(RET_USER_NOTIF);
            let fd = sys
                .sys_seccomp(SET_MODE_FILTER, FLAG_NEW_LISTENER, p.at())
                .unwrap();
            let l = listener(sys, fd);
            assert!(!l.notifier().is_orphaned(), "this thread has it");
            assert_eq!(sys.linux_process().fd_cloexec(fd.into()), Ok(true));
            assert_eq!(mode(sys), (MODE_FILTER, 1));
            // A plain filter on top is fine; a second listener is not.
            assert_eq!(sys.sys_seccomp(SET_MODE_FILTER, 0, p.at()), Ok(0));
            assert_eq!(
                sys.sys_seccomp(SET_MODE_FILTER, FLAG_NEW_LISTENER, p.at()),
                Err(LxError::EBUSY)
            );
            assert_eq!(mode(sys), (MODE_FILTER, 2));
            // The thread dies: nobody can post any more.
            sys.thread.linux_ext().unwrap().release_seccomp();
            assert!(l.notifier().is_orphaned());
        })
    });
}

#[test]
fn the_listener_ioctls_meet_user_memory() {
    use super::notify::*;
    use linux_object::seccomp::{Data, ARCH_NATIVE};
    on_a_thread(&a_process(47_920), |sys| {
        Box::pin(async move {
            assert_eq!(sys.sys_prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), Ok(0));
            let p = Prog::answering(RET_USER_NOTIF);
            let flags = FLAG_NEW_LISTENER | FLAG_TSYNC | FLAG_TSYNC_ESRCH;
            let fd = sys.sys_seccomp(SET_MODE_FILTER, flags, p.at()).unwrap();
            let l = listener(sys, fd);
            let data = Data {
                nr: 110,
                arch: ARCH_NATIVE,
                ip: 0x40_0000,
                args: [0; 6],
            };
            let ticket = l.notifier().post(sys.thread.id(), data).unwrap();
            let ioctl = |cmd: u32, arg: usize| sys.sys_seccomp_notify_ioctl(&l, cmd as usize, arg);

            // A buffer that is not all zeros, and none at all.
            let mut req = [0u8; 80];
            req[8] = 0xff;
            assert_eq!(
                ioctl(NOTIF_RECV, req.as_mut_ptr() as usize).await,
                Err(LxError::EINVAL)
            );
            assert_eq!(ioctl(NOTIF_RECV, 0).await, Err(LxError::EFAULT));
            let mut req = [0u8; 80];
            assert_eq!(ioctl(NOTIF_RECV, req.as_mut_ptr() as usize).await, Ok(0));
            let id = u64::from_ne_bytes(req[0..8].try_into().unwrap());
            assert_eq!(id, ticket.id());
            let pid = u32::from_ne_bytes(req[8..12].try_into().unwrap());
            assert_eq!(pid as u64, sys.thread.id());
            assert_eq!(&req[16..80], &data.to_bytes());

            assert_eq!(
                ioctl(NOTIF_ID_VALID, &id as *const u64 as usize).await,
                Ok(0)
            );
            assert_eq!(
                ioctl(NOTIF_ID_VALID_WRONG_DIR, &id as *const u64 as usize).await,
                Ok(0)
            );
            assert_eq!(
                ioctl(NOTIF_SET_FLAGS, 0xffff_ffff).await,
                Err(LxError::EINVAL)
            );
            assert_eq!(ioctl(NOTIF_SET_FLAGS, 1).await, Ok(0));
            assert_eq!(ioctl(0x1234, 0).await, Err(LxError::EINVAL));

            // ADDFD: the size is the caller's, and what lies past the fields
            // this kernel knows must be zeros.
            let mut addfd = [0u8; 40];
            addfd[0..8].copy_from_slice(&id.to_ne_bytes());
            addfd[12..16].copy_from_slice(&(fd as u32).to_ne_bytes());
            let at = addfd.as_mut_ptr() as usize;
            let sized = |n: u32| 0x4000_2103 | (n << 16);
            assert_eq!(
                ioctl(sized(16), at).await,
                Err(LxError::EINVAL),
                "too small"
            );
            addfd[30] = 0xaa;
            assert_eq!(ioctl(sized(40), at).await, Err(LxError::E2BIG));
            addfd[30] = 0;
            addfd[20..24].copy_from_slice(&(!0o2_000_000u32).to_ne_bytes());
            assert_eq!(
                ioctl(sized(24), at).await,
                Err(LxError::EINVAL),
                "newfd_flags"
            );
            addfd[20..24].copy_from_slice(&0u32.to_ne_bytes());
            addfd[8..12].copy_from_slice(&0xffu32.to_ne_bytes());
            assert_eq!(ioctl(sized(24), at).await, Err(LxError::EINVAL), "flags");
            addfd[8..12].copy_from_slice(&0u32.to_ne_bytes());
            addfd[16..20].copy_from_slice(&1u32.to_ne_bytes());
            assert_eq!(
                ioctl(sized(24), at).await,
                Err(LxError::EINVAL),
                "newfd without SETFD"
            );
            addfd[16..20].copy_from_slice(&0u32.to_ne_bytes());
            addfd[12..16].copy_from_slice(&999u32.to_ne_bytes());
            assert_eq!(ioctl(sized(24), at).await, Err(LxError::EBADF));

            // The answer.
            let mut resp = [0u8; 24];
            resp[0..8].copy_from_slice(&id.to_ne_bytes());
            resp[8..16].copy_from_slice(&7i64.to_ne_bytes());
            resp[20..24].copy_from_slice(&1u32.to_ne_bytes());
            assert_eq!(
                ioctl(NOTIF_SEND, resp.as_ptr() as usize).await,
                Err(LxError::EINVAL)
            );
            resp[20..24].copy_from_slice(&0u32.to_ne_bytes());
            assert_eq!(ioctl(NOTIF_SEND, resp.as_ptr() as usize).await, Ok(0));
            assert_eq!(
                ticket.step(&mut |_| unreachable!()),
                linux_object::seccomp::notify::Step::Done(
                    linux_object::seccomp::notify::Answer::Return(7)
                )
            );
            drop(ticket);
            assert_eq!(
                ioctl(NOTIF_ID_VALID, &id as *const u64 as usize).await,
                Err(LxError::ENOENT)
            );
        })
    });
}
