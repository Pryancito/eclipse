//! Where a system call meets the thread's seccomp mode.

use super::*;

/// Ask the thread's seccomp mode about a system call it is making: whether
/// it is not to be made, in which case what happens instead has happened.
/// The context is already past the instruction, and on the thread.
///
/// Out of line: no thread without a mode comes here. The syscall path asks
/// through [`super::ptrace_stops::seccomp`]; this is the vsyscall page's way
/// in (x86_64's), and the tests'.
#[cfg(any(target_arch = "x86_64", test))]
#[cold]
#[inline(never)]
pub(super) async fn seccomp_refuses(
    thread: &CurrentThread,
    num: usize,
    args: &[usize; 6],
    ip: usize,
) -> ZxResult<bool> {
    let (data, verdict) = seccomp_judge(thread, num, args, ip);
    seccomp_act(thread, verdict, &data, num, ip).await
}

/// The call as seccomp sees it, and what the thread's filters say of it.
pub(super) fn seccomp_judge(
    thread: &CurrentThread,
    num: usize,
    args: &[usize; 6],
    ip: usize,
) -> (linux_object::seccomp::Data, linux_object::seccomp::Verdict) {
    #[cfg(not(target_arch = "x86_64"))]
    use linux_object::process::Abi;
    use linux_object::seccomp::{Data, Verdict, ARCH_FREEBSD, ARCH_I386, ARCH_NATIVE};
    let abi = thread.proc().linux().abi();
    let arch = match abi {
        Abi::Freebsd => ARCH_FREEBSD,
        _ if abi.is_32bit() => ARCH_I386,
        _ => ARCH_NATIVE,
    };
    // `syscall_get_arguments` of a 32-bit call is six 32-bit registers.
    let args = args.map(|a| {
        if abi.is_32bit() {
            a as u32 as u64
        } else {
            a as u64
        }
    });
    let data = Data {
        nr: num as u32,
        arch,
        ip: ip as u64,
        args,
    };
    let verdict = match thread.linux_ext() {
        Some(ext) => run_with_irq_enable! { ext.seccomp_verdict(&data) },
        None => Verdict::Allow,
    };
    (data, verdict)
}

/// What [`seccomp_refuses`] does with the verdict it got for `data`.
pub(super) async fn seccomp_act(
    thread: &CurrentThread,
    verdict: linux_object::seccomp::Verdict,
    data: &linux_object::seccomp::Data,
    num: usize,
    ip: usize,
) -> ZxResult<bool> {
    use linux_object::error::LxError;
    use linux_object::seccomp::Verdict;
    // Only x86_64 runs FreeBSD programs, whose errors are told otherwise.
    #[cfg(target_arch = "x86_64")]
    let abi = thread.proc().linux().abi();
    let arch = data.arch;
    let errno = match verdict {
        Verdict::Allow => return Ok(false),
        Verdict::Log => {
            info!(
                "[seccomp] pid={} ({}) syscall {} (arch {:#x}) at pc={:#x}: logged, allowed",
                thread.proc().id(),
                thread.proc().name(),
                num,
                arch,
                ip,
            );
            return Ok(false);
        }
        Verdict::Errno(e) => e as usize,
        Verdict::UserNotif => return seccomp_user_notif(thread, data).await,
        // No tracer that asked for it (`PTRACE_O_TRACESECCOMP`) to decide:
        // see `ptrace_stops::seccomp` for one that did.
        Verdict::Trace(_) => LxError::ENOSYS as usize,
        // `force_sig_seccomp`, with the registers as they went in: the
        // handler finds the call's number where its result would be, and
        // what it leaves there is the result.
        Verdict::Trap(data) => {
            let info = SigInfo::seccomp(data, ip, num as i32, arch);
            force_fault_signal(thread, Signal::SIGSYS, info);
            return Ok(true);
        }
        Verdict::KillThread | Verdict::KillProcess | Verdict::KillStrict => {
            seccomp_kill(thread, verdict, data);
            return Ok(true);
        }
    };
    thread.with_context(|ctx| {
        #[cfg(target_arch = "x86_64")]
        if abi == Abi::Freebsd {
            // An error is the positive number with the carry flag set.
            let g = ctx.general_mut();
            g.rax = errno;
            if errno != 0 {
                g.rflags |= 1;
            } else {
                g.rflags &= !1;
            }
            return;
        }
        ctx.set_field(UserContextField::ReturnValue, errno.wrapping_neg());
    })?;
    Ok(true)
}

/// A filter answered `SECCOMP_RET_USER_NOTIF`: ask its listener and wait
/// for the answer. Whether the call is not to be made, as for
/// [`seccomp_act`]; when a signal cut the wait short, the run loop hears of
/// it from `take_seccomp_cut`, to make the call again as the filter says.
async fn seccomp_user_notif(
    thread: &CurrentThread,
    data: &linux_object::seccomp::Data,
) -> ZxResult<bool> {
    use linux_object::error::LxError;
    use linux_object::seccomp::notify::{self, Answer};
    let Some(ext) = thread.linux_ext() else {
        return Ok(false);
    };
    let ret = match ext.seccomp_listener(data) {
        None => -(LxError::ENOSYS as isize),
        Some(n) => match notify::ask(&n, &thread.inner(), *data).await {
            Answer::Continue => return Ok(false),
            Answer::Return(v) => v,
            Answer::Interrupted { always } => {
                ext.set_seccomp_cut(always);
                -(LxError::EINTR as isize)
            }
        },
    };
    thread.with_context(|ctx| ctx.set_field(UserContextField::ReturnValue, ret as usize))?;
    Ok(true)
}

/// A system call seccomp kills for: no handler runs, whatever the process
/// has installed or blocked, and init is no exception.
///
/// The thread alone when that is what was asked and it has siblings
/// (`do_exit`), and the process otherwise, which also covers a thread that
/// was the last: `__seccomp_filter` makes the same two cases.
pub(super) fn seccomp_kill(
    thread: &CurrentThread,
    verdict: linux_object::seccomp::Verdict,
    data: &linux_object::seccomp::Data,
) {
    use linux_object::seccomp::Verdict;
    let signal = match verdict {
        Verdict::KillStrict => Signal::SIGKILL,
        _ => Signal::SIGSYS,
    };
    let alone = thread.proc().thread_ids().len() <= 1;
    let whole = alone || verdict == Verdict::KillProcess;
    error!(
        "[seccomp] pid={} ({}) tid={} made syscall {} (arch {:#x}) at pc={:#x} [{}], which its \
         filter forbids: {} killed by {:?}",
        thread.proc().id(),
        thread.proc().name(),
        thread.id(),
        data.nr,
        data.arch,
        data.ip,
        describe_addr(&thread.proc().vmar(), data.ip as usize),
        if whole { "process" } else { "thread" },
        signal,
    );
    let exit_code = undeliverable_fault_exit_code(signal);
    if whole {
        thread.proc().exit(exit_code);
    }
    thread.exit_linux(exit_code as i32);
}
