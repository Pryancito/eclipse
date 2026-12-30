//! seccomp where it is enforced: a system call that traps in, and what the
//! thread finds when it goes back, if it does.

use super::*;
use linux_object::kmem::Charge;
use linux_object::process::exit_code_killed_by;
use linux_object::seccomp::{
    op, Filter, Insn, Seccomp, ARCH_I386, ARCH_NATIVE, RET_ALLOW, RET_ERRNO, RET_KILL_PROCESS,
    RET_KILL_THREAD, RET_TRACE, RET_TRAP,
};

/// The trap number a 64-bit `syscall` comes in with.
const SYSCALL: usize = 0x100;
const GETPID: usize = 39;
const READ: usize = 0;
/// The Zircon gateway's first number, which a build without the gateway
/// takes for an unknown number like any other.
#[cfg(feature = "zircon-gateway")]
const GATEWAY: usize = ZIRCON_GATEWAY_BASE;
#[cfg(not(feature = "zircon-gateway"))]
const GATEWAY: usize = 0x5a00_0000;

/// Put the thread in a filter that answers `k` to everything.
fn answer_everything(ct: &CurrentThread, k: u32) {
    let prog = alloc::vec![Insn {
        code: op::RET_K,
        jt: 0,
        jf: 0,
        k,
    }];
    let filter = Filter::new(prog, None, Charge::none()).unwrap();
    ct.lock_linux().set_seccomp(Seccomp::Filter(filter));
}

/// The thread makes `num`.
fn make(ct: &CurrentThread, num: usize) {
    let mut ctx = a_trap(SYSCALL);
    ctx.general_mut().rax = num;
    ctx.general_mut().rdi = 0x77;
    assert!(answered(trap_and_park(ct, ctx)).expect("handled").is_none());
}

fn rax(ct: &CurrentThread) -> usize {
    ct.with_context(|ctx| ctx.general().rax).unwrap()
}

#[test]
fn an_allowed_call_is_made_and_a_refused_one_answers_its_errno() {
    fn body(ct: CurrentThread) -> ThreadFuture {
        answer_everything(&ct, RET_ALLOW);
        make(&ct, GETPID);
        assert_eq!(rax(&ct), ct.proc().id() as usize);

        answer_everything(&ct, RET_ERRNO | 13);
        make(&ct, GETPID);
        assert_eq!(rax(&ct) as isize, -13);

        // An errno of 0 is how a filter says "done" to a call not made.
        answer_everything(&ct, RET_ERRNO);
        make(&ct, GETPID);
        assert_eq!(rax(&ct), 0);

        answer_everything(&ct, RET_TRACE);
        make(&ct, GETPID);
        assert_eq!(rax(&ct) as isize, -38, "no tracer to ask: ENOSYS");
        assert!(ct.proc().exit_code().is_none());
        done(ct)
    }
    with_a_linux_thread(body);
}

#[test]
fn a_trapped_call_is_a_sigsys_that_says_which_and_leaves_the_registers() {
    fn body(ct: CurrentThread) -> ThreadFuture {
        install(&ct, Signal::SIGSYS, a_handler());
        answer_everything(&ct, RET_TRAP | 5);
        make(&ct, GETPID);
        assert_eq!(rax(&ct), GETPID, "the number, not a result");
        let info = take_pending(&ct, Signal::SIGSYS);
        assert!(info == SigInfo::seccomp(5, AT, GETPID as i32, ARCH_NATIVE));
        let b = info.as_bytes();
        let int = |at: usize| i32::from_ne_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        // As `siginfo_t` has them: si_signo, si_errno, si_code, then
        // si_call_addr, si_syscall and si_arch from byte 16.
        assert_eq!((int(0), int(4), int(8)), (31, 5, 1));
        assert_eq!(b[16..24], AT.to_ne_bytes());
        assert_eq!((int(24), int(28) as u32), (39, ARCH_NATIVE));
        done(ct)
    }
    with_a_linux_thread(body);
}

#[test]
fn a_call_it_kills_for_runs_no_handler_and_is_a_death_by_sigsys() {
    fn killed(ct: CurrentThread, k: u32) -> ThreadFuture {
        install(&ct, Signal::SIGSYS, a_handler());
        answer_everything(&ct, k);
        make(&ct, GETPID);
        assert!(!pending(&ct, Signal::SIGSYS));
        assert!(thread_should_stop(&ct));
        assert_eq!(
            ct.proc().exit_code(),
            Some(exit_code_killed_by(Signal::SIGSYS as u8))
        );
        done(ct)
    }
    with_a_linux_thread(|ct| killed(ct, RET_KILL_PROCESS));
    // Its only thread, so the process goes with it.
    with_a_linux_thread(|ct| killed(ct, RET_KILL_THREAD));
}

#[test]
fn a_thread_it_kills_leaves_its_siblings() {
    fn body(ct: CurrentThread) -> ThreadFuture {
        let sibling = Thread::create_linux(ct.proc()).unwrap();
        answer_everything(&ct, RET_KILL_THREAD);
        make(&ct, GETPID);
        assert!(thread_should_stop(&ct), "this one is over");
        assert!(ct.proc().exit_code().is_none(), "the process is not");
        sibling.terminate_abandoned();
        done(ct)
    }
    with_a_linux_thread(body);
}

#[test]
fn strict_mode_kills_with_sigkill_for_a_fifth_call() {
    fn body(ct: CurrentThread) -> ThreadFuture {
        ct.lock_linux().set_seccomp(Seccomp::Strict);
        make(&ct, READ);
        assert_eq!(rax(&ct) as isize, -9, "made: descriptor 0x77 is EBADF");
        make(&ct, GETPID);
        assert_eq!(
            ct.proc().exit_code(),
            Some(exit_code_killed_by(Signal::SIGKILL as u8))
        );
        done(ct)
    }
    with_a_linux_thread(body);
}

/// A number the Zircon gateway or a redirect would take is asked about like
/// any other, and a number no table has too.
#[test]
fn no_number_goes_around_it() {
    fn body(ct: CurrentThread) -> ThreadFuture {
        answer_everything(&ct, RET_ERRNO | 1);
        for num in [GATEWAY, GATEWAY + 4, 99_999] {
            make(&ct, num);
            assert_eq!(rax(&ct) as isize, -1, "{:#x}", num);
        }
        done(ct)
    }
    with_a_linux_thread(body);
}

/// `int $0x80` from a 32-bit process: i386's table and six 32-bit
/// arguments, whatever the kernel last left in the upper halves.
#[test]
fn a_32_bit_call_is_i386s_with_32_bit_arguments() {
    fn body(ct: CurrentThread) -> ThreadFuture {
        ct.proc().linux().set_abi(Abi::Linux32);
        install(&ct, Signal::SIGSYS, a_handler());
        // Traps when the first argument's high half is anything.
        let st = |code, k| Insn {
            code,
            jt: 0,
            jf: 0,
            k,
        };
        let prog = alloc::vec![
            st(op::LD_W_ABS, 20),
            Insn {
                code: op::JEQ_K,
                jt: 0,
                jf: 1,
                k: 0,
            },
            st(op::RET_K, RET_TRAP),
            st(op::RET_K, RET_KILL_PROCESS),
        ];
        let filter = Filter::new(prog, None, Charge::none()).unwrap();
        ct.lock_linux().set_seccomp(Seccomp::Filter(filter));
        assert!(async_std::task::block_on(seccomp_refuses(&ct, 20, &[usize::MAX; 6], AT)).unwrap());
        assert!(take_pending(&ct, Signal::SIGSYS) == SigInfo::seccomp(0, AT, 20, ARCH_I386));
        done(ct)
    }
    with_a_linux_thread(body);
}
