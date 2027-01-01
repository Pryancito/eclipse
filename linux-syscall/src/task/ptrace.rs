//! `ptrace(2)`: the tracer's side. The tracee's (stops, the registry, what
//! its tracer's `wait*` sees) is `linux_object::process::ptrace`.
//!
//! The order of the checks is Linux's (`SYSCALL_DEFINE4(ptrace)`):
//! `PTRACE_TRACEME` first, then the task, then `PTRACE_ATTACH` and
//! `PTRACE_SEIZE`, then `ptrace_check_attach()` -- the caller must be the
//! tracer and the tracee in a ptrace-stop (`ESRCH` otherwise, except for
//! `PTRACE_KILL` and `PTRACE_INTERRUPT`) -- then the request itself, where
//! an unknown one is `EIO`.
//!
//! The register requests are each architecture's: x86_64's here, and
//! aarch64's and riscv64's (register sets only, as on Linux) in
//! [`arm64`] and [`riscv`]. The numbers only x86_64 uses are left unused
//! on the other two.
#![cfg_attr(not(target_arch = "x86_64"), allow(dead_code, unused_imports))]

#[cfg(target_arch = "aarch64")]
mod arm64;
#[cfg(target_arch = "riscv64")]
mod riscv;

use super::*;
use core::convert::TryInto;
use linux_object::process::ptrace::thread_of_tid;
use linux_object::process::ptrace::{self, opt, regs, Resume, StopKind, Tracee};
use linux_object::process::LinuxProcess;
use linux_object::signal::Signal as LinuxSignal;
use zircon_object::task::{Status, Thread};

/// The requests.
pub(crate) mod req {
    pub const TRACEME: usize = 0;
    pub const PEEKTEXT: usize = 1;
    pub const PEEKDATA: usize = 2;
    pub const PEEKUSER: usize = 3;
    pub const POKETEXT: usize = 4;
    pub const POKEDATA: usize = 5;
    pub const POKEUSER: usize = 6;
    pub const CONT: usize = 7;
    pub const KILL: usize = 8;
    pub const SINGLESTEP: usize = 9;
    pub const GETREGS: usize = 12;
    pub const SETREGS: usize = 13;
    pub const GETFPREGS: usize = 14;
    pub const SETFPREGS: usize = 15;
    pub const ATTACH: usize = 16;
    pub const DETACH: usize = 17;
    pub const SYSCALL: usize = 24;
    pub const ARCH_PRCTL: usize = 30;
    pub const SYSEMU: usize = 31;
    pub const SYSEMU_SINGLESTEP: usize = 32;
    pub const SETOPTIONS: usize = 0x4200;
    pub const GETEVENTMSG: usize = 0x4201;
    pub const GETSIGINFO: usize = 0x4202;
    pub const SETSIGINFO: usize = 0x4203;
    pub const GETREGSET: usize = 0x4204;
    pub const SETREGSET: usize = 0x4205;
    pub const SEIZE: usize = 0x4206;
    pub const INTERRUPT: usize = 0x4207;
    pub const LISTEN: usize = 0x4208;
    pub const PEEKSIGINFO: usize = 0x4209;
    pub const GETSIGMASK: usize = 0x420a;
    pub const SETSIGMASK: usize = 0x420b;
    pub const SECCOMP_GET_FILTER: usize = 0x420c;
    pub const SECCOMP_GET_METADATA: usize = 0x420d;
    pub const GET_SYSCALL_INFO: usize = 0x420e;
    pub const SET_SYSCALL_INFO: usize = 0x4212;
}

/// `NT_PRSTATUS` and `NT_PRFPREG`, the register sets `PTRACE_GETREGSET`
/// knows.
const NT_PRSTATUS: usize = 1;
const NT_PRFPREG: usize = 2;

/// `AUDIT_ARCH_X86_64`, `AUDIT_ARCH_AARCH64`, `AUDIT_ARCH_RISCV64`: the
/// `arch` of `struct ptrace_syscall_info`.
#[cfg(not(any(target_arch = "aarch64", target_arch = "riscv64")))]
const AUDIT_ARCH: u32 = 0xc000_003e;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xc000_00b7;
#[cfg(target_arch = "riscv64")]
const AUDIT_ARCH: u32 = 0xc000_00f3;

/// `ARCH_SET_GS` .. `ARCH_GET_GS`.
const ARCH_SET_GS: usize = 0x1001;
const ARCH_SET_FS: usize = 0x1002;
const ARCH_GET_FS: usize = 0x1003;
const ARCH_GET_GS: usize = 0x1004;

/// `PTRACE_SEIZE`'s `PTRACE_SEIZE_DEVEL` and the flags it takes: only the
/// options.
const SEIZE_FLAGS: usize = opt::MASK as usize;

impl Syscall<'_> {
    /// `ptrace(request, pid, addr, data)`.
    pub fn sys_ptrace(
        &mut self,
        request: usize,
        pid: usize,
        addr: usize,
        data: usize,
    ) -> SysResult {
        info!(
            "ptrace: request={:#x} pid={} addr={:#x} data={:#x}",
            request, pid, addr, data
        );
        if request == req::TRACEME {
            return self.ptrace_traceme();
        }
        let pid = self.vpid(pid as i32 as KoID);
        if request == req::ATTACH || request == req::SEIZE {
            let execing = linux_object::process::find_task(pid)
                .and_then(|p| p.try_linux().map(LinuxProcess::exec_in_progress));
            if execing == Some(true) {
                return Err(LxError::EAGAIN);
            }
        }
        let thread = thread_of_tid(pid).ok_or(LxError::ESRCH)?;
        if request == req::ATTACH || request == req::SEIZE {
            return self.ptrace_attach(&thread, request == req::SEIZE, addr, data);
        }
        let me = self.zircon_process().id();
        let t = ptrace::tracee_of(&thread)
            .filter(|t| t.tracer == me)
            .ok_or(LxError::ESRCH)?;
        match request {
            req::KILL => {
                let _ = linux_object::process::send_signal_to_process(
                    thread.proc().id() as usize,
                    LinuxSignal::SIGKILL,
                );
                return Ok(0);
            }
            req::INTERRUPT => {
                if !t.state().seized {
                    return Err(LxError::EIO);
                }
                t.state().interrupt = true;
                ptrace::wake(&t);
                return Ok(0);
            }
            _ => {}
        }
        if !t.is_stopped() {
            return Err(LxError::ESRCH);
        }
        self.ptrace_stopped(&thread, &t, request, addr, data)
    }

    /// `PTRACE_TRACEME`: the parent traces the caller.
    fn ptrace_traceme(&mut self) -> SysResult {
        let parent = self
            .linux_process()
            .parent()
            .filter(|p| !matches!(p.status(), Status::Exited(_)))
            .ok_or(LxError::EPERM)?;
        let parent_cap = parent.try_linux().is_some_and(|lp| {
            lp.credentials()
                .capable(linux_object::process::CAP_SYS_PTRACE)
        });
        if !ptrace::yama::may_traceme(parent_cap) {
            return Err(LxError::EPERM);
        }
        if !linux_object::landlock::may_be_traced_by(&parent) {
            return Err(LxError::EPERM);
        }
        let thread = self.thread.inner();
        let t = ptrace::attach(&thread, parent.id(), false, 0)?;
        t.state().cap_at_attach = parent_cap;
        Ok(0)
    }

    /// `PTRACE_ATTACH` (a `SIGSTOP` follows) and `PTRACE_SEIZE` (with the
    /// options in `data`).
    fn ptrace_attach(
        &mut self,
        thread: &Arc<Thread>,
        seize: bool,
        addr: usize,
        data: usize,
    ) -> SysResult {
        if seize && (addr != 0 || data & !SEIZE_FLAGS != 0) {
            return Err(LxError::EIO);
        }
        let target = thread.proc();
        // A thread of the caller's own process is no tracee of its
        // (`same_thread_group`).
        if target.id() == self.zircon_process().id() {
            return Err(LxError::EPERM);
        }
        let target_linux = target.try_linux().ok_or(LxError::EPERM)?;
        if matches!(target.status(), Status::Exited(_)) {
            return Err(LxError::ESRCH);
        }
        if !LinuxProcess::may_attach_to(
            &self.linux_process().credentials(),
            &target_linux.credentials(),
            false,
            target_linux.dumpable(),
        ) || !linux_object::landlock::may_ptrace_process(target)
        {
            return Err(LxError::EPERM);
        }
        let creds = self.linux_process().credentials();
        if !ptrace::yama::may_attach(
            self.zircon_process(),
            target,
            creds.capable(linux_object::process::CAP_SYS_PTRACE),
        ) {
            return Err(LxError::EPERM);
        }
        if !hunter::check_process_write(self.zircon_process().id(), target.id()) {
            return Err(LxError::EPERM);
        }
        if seize {
            self.may_suspend_seccomp(data)?;
        }
        let options = if seize { data as u32 } else { 0 };
        let t = ptrace::attach(thread, self.zircon_process().id(), seize, options)?;
        t.state().cap_at_attach = creds.capable(linux_object::process::CAP_SYS_PTRACE);
        // An exec that changed the target's ids between the check above and
        // the attach did not see this tracer: judge the target it became.
        if !LinuxProcess::may_attach_to(
            &creds,
            &target_linux.credentials(),
            false,
            target_linux.dumpable(),
        ) {
            ptrace::detach(&t, 0);
            return Err(LxError::EPERM);
        }
        // A job-stopped process re-enters its stop as a group-stop the
        // tracer sees, with no `SIGSTOP` of its own.
        if target_linux.is_job_stopped() {
            linux_object::process::ptrace::wake_job_stopped(target);
        } else if !seize {
            let info = linux_object::signal::SigInfo::from_user(
                LinuxSignal::SIGSTOP,
                0,
                0,
                linux_object::signal::SignalCode::USER,
            );
            crate::signal::queue_signal_to_thread(thread, LinuxSignal::SIGSTOP, info)?;
        }
        Ok(0)
    }

    /// The requests that need the tracee in a ptrace-stop.
    fn ptrace_stopped(
        &mut self,
        thread: &Arc<Thread>,
        t: &Arc<Tracee>,
        request: usize,
        addr: usize,
        data: usize,
    ) -> SysResult {
        match request {
            req::PEEKTEXT | req::PEEKDATA | req::POKETEXT | req::POKEDATA
                if !may_access_vm(thread, t) =>
            {
                Err(LxError::EIO)
            }
            req::PEEKTEXT | req::PEEKDATA => {
                let mut word = [0u8; 8];
                if !ptrace::peek(&thread.proc().vmar(), addr, &mut word) {
                    return Err(LxError::EIO);
                }
                UserOutPtr::<u64>::from(data).write(u64::from_le_bytes(word))?;
                Ok(0)
            }
            req::POKETEXT | req::POKEDATA => {
                if !hunter::check_process_write(self.zircon_process().id(), thread.proc().id()) {
                    return Err(LxError::EPERM);
                }
                if !ptrace::poke(&thread.proc().vmar(), addr, &(data as u64).to_le_bytes()) {
                    return Err(LxError::EIO);
                }
                Ok(0)
            }
            req::CONT => self.ptrace_resume(thread, t, Resume::Cont, data),
            req::SYSCALL => self.ptrace_resume(thread, t, Resume::Syscall, data),
            req::SINGLESTEP => self.ptrace_resume(thread, t, Resume::SingleStep, data),
            req::SYSEMU => self.ptrace_resume(thread, t, Resume::Sysemu, data),
            req::SYSEMU_SINGLESTEP => self.ptrace_resume(thread, t, Resume::SysemuSingleStep, data),
            req::LISTEN => {
                let in_group = matches!(t.state().stop, Some(StopKind::Group(_)));
                if !t.state().seized || !in_group {
                    return Err(LxError::EIO);
                }
                t.state().resume = Some((Resume::Listen, 0));
                ptrace::wake(t);
                Ok(0)
            }
            req::DETACH => {
                let sig = resume_signal(data)?;
                set_single_step(thread, t, false);
                ptrace::detach(t, sig);
                Ok(0)
            }
            req::SETOPTIONS => {
                if data & !(opt::MASK as usize) != 0 {
                    return Err(LxError::EINVAL);
                }
                self.may_suspend_seccomp(data)?;
                t.state().options = data as u32;
                Ok(0)
            }
            req::GETEVENTMSG => {
                let msg = t.state().event_msg;
                UserOutPtr::<u64>::from(data).write(msg)?;
                Ok(0)
            }
            req::GETSIGINFO => {
                let info = t.state().siginfo.ok_or(LxError::EINVAL)?;
                UserOutPtr::<linux_object::signal::SigInfo>::from(data).write(info)?;
                Ok(0)
            }
            req::SETSIGINFO => {
                let info = UserInPtr::<linux_object::signal::SigInfo>::from(data).read()?;
                let mut s = t.state();
                if s.siginfo.is_none() {
                    return Err(LxError::EINVAL);
                }
                s.siginfo = Some(info);
                Ok(0)
            }
            req::GETSIGMASK => {
                if addr != 8 {
                    return Err(LxError::EINVAL);
                }
                let mask = thread.lock_linux().signal_mask();
                UserOutPtr::<u64>::from(data).write(mask.val())?;
                Ok(0)
            }
            req::SETSIGMASK => {
                if addr != 8 {
                    return Err(LxError::EINVAL);
                }
                // An io thread's mask is the kernel's: all blocked but
                // `SIGKILL` and `SIGSTOP`.
                if crate::file::io_uring::is_io_thread(thread.id()) {
                    return Err(LxError::EPERM);
                }
                let v = UserInPtr::<u64>::from(data).read()?;
                let mut mask = linux_object::signal::Sigset::new(v as _);
                mask.remove(LinuxSignal::SIGKILL);
                mask.remove(LinuxSignal::SIGSTOP);
                thread.lock_linux().set_signal_mask(mask);
                Ok(0)
            }
            req::PEEKSIGINFO => peek_siginfo(thread, addr, data),
            req::SECCOMP_GET_FILTER | req::SECCOMP_GET_METADATA => {
                self.ptrace_seccomp(thread, request, addr, data)
            }
            req::GET_SYSCALL_INFO => syscall_info_request(thread, t, addr, data),
            req::SET_SYSCALL_INFO => set_syscall_info(thread, t, addr, data),
            super::sud::PTRACE_GET_CONFIG => super::sud::ptrace_get_config(thread, addr, data),
            super::sud::PTRACE_SET_CONFIG => super::sud::ptrace_set_config(thread, addr, data),
            _ => self.ptrace_regs(thread, t, request, addr, data),
        }
    }

    /// `check_ptrace_options`: `PTRACE_O_SUSPEND_SECCOMP` turns a tracee's
    /// filters off, which only an administrator outside seccomp may do.
    fn may_suspend_seccomp(&self, options: usize) -> LxResult<()> {
        use linux_object::process::CAP_SYS_ADMIN;
        if options & opt::SUSPEND_SECCOMP as usize != 0
            && (!self.linux_process().capable(CAP_SYS_ADMIN)
                || self.thread.lock_linux().seccomp().is_on())
        {
            return Err(LxError::EPERM);
        }
        Ok(())
    }

    /// `PTRACE_SECCOMP_GET_FILTER` (the program of the `addr`-th filter,
    /// counted from the oldest, to `data`; its length) and
    /// `PTRACE_SECCOMP_GET_METADATA` (the `struct seccomp_metadata` at
    /// `data`, `addr` bytes of it, says which filter): for a tracer with
    /// `CAP_SYS_ADMIN` and no seccomp of its own, as on Linux.
    fn ptrace_seccomp(
        &mut self,
        thread: &Arc<Thread>,
        request: usize,
        addr: usize,
        data: usize,
    ) -> SysResult {
        use linux_object::process::CAP_SYS_ADMIN;
        if !self.linux_process().capable(CAP_SYS_ADMIN)
            || self.thread.lock_linux().seccomp().is_on()
        {
            return Err(LxError::EACCES);
        }
        let (size, off) = if request == req::SECCOMP_GET_METADATA {
            let size = addr.min(16);
            if size < 8 {
                return Err(LxError::EINVAL);
            }
            (size, UserInPtr::<u64>::from(data).read_unaligned()?)
        } else {
            (0, addr as u64)
        };
        let seccomp = thread.lock_linux().seccomp().clone();
        let chain = seccomp.chain().ok_or(LxError::EINVAL)?;
        let filter = chain.nth_from_oldest(off).ok_or(LxError::ENOENT)?;
        if request == req::SECCOMP_GET_METADATA {
            /// `SECCOMP_FILTER_FLAG_LOG`.
            const FLAG_LOG: u64 = 1 << 1;
            let flags = if filter.logs() { FLAG_LOG } else { 0 };
            let mut md = [0u8; 16];
            md[..8].copy_from_slice(&off.to_le_bytes());
            md[8..].copy_from_slice(&flags.to_le_bytes());
            UserOutPtr::<u8>::from(data).write_array(&md[..size])?;
            return Ok(size);
        }
        let prog = filter.program();
        if data != 0 {
            let bytes: Vec<u8> = prog.iter().flat_map(|i| i.to_bytes()).collect();
            UserOutPtr::<u8>::from(data).write_array(&bytes)?;
        }
        Ok(prog.len())
    }

    /// `PTRACE_CONT` and its kin: the tracee goes on as `mode` says, with
    /// signal `data` delivered (0: none).
    fn ptrace_resume(
        &mut self,
        thread: &Arc<Thread>,
        t: &Arc<Tracee>,
        mode: Resume,
        data: usize,
    ) -> SysResult {
        let sig = resume_signal(data)?;
        // No single step on riscv64, and no `PTRACE_SYSEMU` either: both
        // are requests Linux does not know there.
        #[cfg(target_arch = "riscv64")]
        if mode.steps() || mode.emulates_syscall() {
            return Err(LxError::EIO);
        }
        set_single_step(thread, t, mode.steps());
        t.state().resume = Some((mode, sig));
        ptrace::wake(t);
        Ok(0)
    }

    /// The register requests.
    #[cfg(target_arch = "x86_64")]
    fn ptrace_regs(
        &mut self,
        thread: &Arc<Thread>,
        t: &Arc<Tracee>,
        request: usize,
        addr: usize,
        data: usize,
    ) -> SysResult {
        match request {
            req::GETREGS => {
                let u = get_regs(thread, t)?;
                UserOutPtr::<u8>::from(data).write_array(&u.as_bytes())?;
                Ok(0)
            }
            req::SETREGS => {
                let bytes = UserInPtr::<u8>::from(data).read_array(regs::REGS_SIZE)?;
                let u = regs::UserRegs::from_bytes(&bytes).ok_or(LxError::EIO)?;
                set_regs(thread, t, &u)?;
                Ok(0)
            }
            req::PEEKUSER => {
                let v = match regs::user_slot(addr as u64).ok_or(LxError::EIO)? {
                    regs::UserSlot::Reg(i) => get_regs(thread, t)?.0[i],
                    regs::UserSlot::DebugReg(i) => t.state().debugreg[i],
                    regs::UserSlot::Other => 0,
                };
                UserOutPtr::<u64>::from(data).write(v)?;
                Ok(0)
            }
            req::POKEUSER => {
                match regs::user_slot(addr as u64).ok_or(LxError::EIO)? {
                    regs::UserSlot::Reg(i) => {
                        let mut u = get_regs(thread, t)?;
                        u.0[i] = data as u64;
                        set_regs(thread, t, &u)?;
                    }
                    regs::UserSlot::DebugReg(i) => t.state().debugreg[i] = data as u64,
                    regs::UserSlot::Other => {}
                }
                Ok(0)
            }
            req::GETFPREGS => {
                let fp = get_fpregs(thread)?;
                UserOutPtr::<u8>::from(data).write_array(&fp)?;
                Ok(0)
            }
            req::SETFPREGS => {
                let fp = UserInPtr::<u8>::from(data).read_array(regs::FPREGS_SIZE)?;
                set_fpregs(thread, &fp)?;
                Ok(0)
            }
            req::GETREGSET | req::SETREGSET => {
                let iov = UserInPtr::<[usize; 2]>::from(data).read()?;
                let (base, len) = (iov[0], iov[1]);
                let size = match addr {
                    NT_PRSTATUS => regs::REGS_SIZE,
                    NT_PRFPREG => regs::FPREGS_SIZE,
                    _ => return Err(LxError::EINVAL),
                };
                let n = len.min(size);
                if request == req::GETREGSET {
                    let bytes: Vec<u8> = match addr {
                        NT_PRSTATUS => get_regs(thread, t)?.as_bytes().to_vec(),
                        _ => get_fpregs(thread)?.to_vec(),
                    };
                    UserOutPtr::<u8>::from(base).write_array(&bytes[..n])?;
                } else {
                    if n < size {
                        return Err(LxError::EINVAL);
                    }
                    let bytes = UserInPtr::<u8>::from(base).read_array(size)?;
                    match addr {
                        NT_PRSTATUS => {
                            let u = regs::UserRegs::from_bytes(&bytes).ok_or(LxError::EIO)?;
                            set_regs(thread, t, &u)?;
                        }
                        _ => set_fpregs(thread, &bytes)?,
                    }
                }
                UserOutPtr::<[usize; 2]>::from(data).write([base, n])?;
                Ok(0)
            }
            req::ARCH_PRCTL => {
                let mut u = get_regs(thread, t)?;
                match data {
                    ARCH_GET_FS => UserOutPtr::<u64>::from(addr).write(u.0[regs::idx::FS_BASE])?,
                    ARCH_GET_GS => UserOutPtr::<u64>::from(addr).write(u.0[regs::idx::GS_BASE])?,
                    ARCH_SET_FS | ARCH_SET_GS => {
                        let at = if data == ARCH_SET_FS {
                            regs::idx::FS_BASE
                        } else {
                            regs::idx::GS_BASE
                        };
                        u.0[at] = addr as u64;
                        set_regs(thread, t, &u).map_err(|_| LxError::EPERM)?;
                    }
                    _ => return Err(LxError::EINVAL),
                }
                Ok(0)
            }
            _ => Err(LxError::EIO),
        }
    }
}

/// `PTRACE_PEEKSIGINFO` (`ptrace_peek_siginfo`): with the
/// `struct ptrace_peeksiginfo_args` at `addr`, up to `nr` of the tracee's
/// pending signals from the `off`-th on, to the `siginfo_t` array at
/// `data`: the ones sent to the thread, or (`PTRACE_PEEKSIGINFO_SHARED`) to
/// its process. How many were copied, or `EFAULT` when not even the first
/// could be.
fn peek_siginfo(thread: &Arc<Thread>, addr: usize, data: usize) -> SysResult {
    use linux_object::signal::SigInfo;
    const SHARED: u32 = 1;
    let arg = UserInPtr::<[u8; 16]>::from(addr).read()?;
    let off = u64::from_le_bytes(arg[..8].try_into().unwrap());
    let flags = u32::from_le_bytes(arg[8..12].try_into().unwrap());
    let nr = i32::from_le_bytes(arg[12..16].try_into().unwrap());
    if flags & !SHARED != 0 || nr < 0 {
        return Err(LxError::EINVAL);
    }
    let infos = if flags & SHARED != 0 {
        let mut all = thread
            .proc()
            .try_linux()
            .map(|lp| lp.shared_pending_infos())
            .unwrap_or_default();
        all.extend(thread.lock_linux().pending_infos(true));
        all
    } else {
        thread.lock_linux().pending_infos(false)
    };
    let size = core::mem::size_of::<SigInfo>();
    let mut copied = 0;
    for info in infos
        .into_iter()
        .skip(usize::try_from(off).unwrap_or(usize::MAX))
        .take(nr as usize)
    {
        if UserOutPtr::<SigInfo>::from(data + copied * size)
            .write(info)
            .is_err()
        {
            if copied == 0 {
                return Err(LxError::EFAULT);
            }
            break;
        }
        copied += 1;
    }
    Ok(copied)
}

/// `PTRACE_GET_SYSCALL_INFO`: `addr` bytes of it to `data`, and its size.
fn syscall_info_request(thread: &Arc<Thread>, t: &Tracee, addr: usize, data: usize) -> SysResult {
    let bytes = syscall_info(thread, t)?;
    let n = addr.min(bytes.len());
    UserOutPtr::<u8>::from(data).write_array(&bytes[..n])?;
    Ok(bytes.len())
}

/// `PTRACE_GETREGSET` or `PTRACE_SETREGSET` (`request`) of a register set
/// whose bytes are `now` now, made of `elem`-byte registers, with the
/// `struct iovec` at `data` (`ptrace_regset`). A get copies out as much
/// as the vector holds; a set writes the registers it holds over `now`
/// and hands the result to `apply`. Either way the vector is left with
/// the length used. A length that is not a whole number of registers is
/// `EINVAL`.
#[cfg(not(target_arch = "x86_64"))]
fn regset(
    request: usize,
    data: usize,
    elem: usize,
    mut now: Vec<u8>,
    apply: impl FnOnce(&[u8]) -> LxResult<()>,
) -> SysResult {
    let iov = UserInPtr::<[usize; 2]>::from(data).read()?;
    let (base, len) = (iov[0], iov[1]);
    if len % elem != 0 {
        return Err(LxError::EINVAL);
    }
    let n = len.min(now.len());
    if request == req::GETREGSET {
        UserOutPtr::<u8>::from(base).write_array(&now[..n])?;
    } else {
        let new = UserInPtr::<u8>::from(base).read_array(n)?;
        now[..n].copy_from_slice(&new);
        apply(&now)?;
    }
    UserOutPtr::<[usize; 2]>::from(data).write([base, n])?;
    Ok(0)
}

/// `ptrace_access_vm`: the memory of a tracee that is no longer dumpable
/// is reached only by a tracer that had `CAP_SYS_PTRACE` when it attached.
fn may_access_vm(thread: &Arc<Thread>, t: &Tracee) -> bool {
    const SUID_DUMP_USER: u8 = 1;
    let dumpable = thread
        .proc()
        .try_linux()
        .map_or(SUID_DUMP_USER, |lp| lp.dumpable());
    dumpable == SUID_DUMP_USER || t.state().cap_at_attach
}

/// The signal a resume or a detach delivers: `EIO` past the last one.
fn resume_signal(data: usize) -> LxResult<u8> {
    if data > 64 {
        return Err(LxError::EIO);
    }
    Ok(data as u8)
}

/// Set (or clear) TF in the tracee's flags for a single step. Cleared only
/// when this set it: a program that steps itself keeps its own.
fn set_single_step(thread: &Arc<Thread>, t: &Tracee, on: bool) {
    #[cfg(target_arch = "x86_64")]
    {
        const TF: usize = 1 << 8;
        let mut s = t.state();
        let _ = thread.with_context(|ctx| {
            let g = ctx.general_mut();
            if on {
                if g.rflags & TF == 0 {
                    g.rflags |= TF;
                    s.forced_tf = true;
                }
            } else if s.forced_tf {
                g.rflags &= !TF;
                s.forced_tf = false;
            }
        });
    }
    #[cfg(target_arch = "aarch64")]
    arm64::set_single_step(thread, t, on);
    #[cfg(target_arch = "riscv64")]
    let _ = (thread, t, on);
}

#[cfg(target_arch = "x86_64")]
fn frame_of(g: &kernel_hal::context::GeneralRegs) -> regs::Frame {
    regs::Frame {
        rax: g.rax as u64,
        rbx: g.rbx as u64,
        rcx: g.rcx as u64,
        rdx: g.rdx as u64,
        rsi: g.rsi as u64,
        rdi: g.rdi as u64,
        rbp: g.rbp as u64,
        rsp: g.rsp as u64,
        r8: g.r8 as u64,
        r9: g.r9 as u64,
        r10: g.r10 as u64,
        r11: g.r11 as u64,
        r12: g.r12 as u64,
        r13: g.r13 as u64,
        r14: g.r14 as u64,
        r15: g.r15 as u64,
        rip: g.rip as u64,
        rflags: g.rflags as u64,
        fsbase: g.fsbase as u64,
        gsbase: g.gsbase as u64,
    }
}

#[cfg(target_arch = "x86_64")]
fn put_frame(g: &mut kernel_hal::context::GeneralRegs, f: &regs::Frame) {
    g.rax = f.rax as usize;
    g.rbx = f.rbx as usize;
    g.rcx = f.rcx as usize;
    g.rdx = f.rdx as usize;
    g.rsi = f.rsi as usize;
    g.rdi = f.rdi as usize;
    g.rbp = f.rbp as usize;
    g.rsp = f.rsp as usize;
    g.r8 = f.r8 as usize;
    g.r9 = f.r9 as usize;
    g.r10 = f.r10 as usize;
    g.r11 = f.r11 as usize;
    g.r12 = f.r12 as usize;
    g.r13 = f.r13 as usize;
    g.r14 = f.r14 as usize;
    g.r15 = f.r15 as usize;
    g.rip = f.rip as usize;
    g.rflags = f.rflags as usize;
    g.fsbase = f.fsbase as usize;
    g.gsbase = f.gsbase as usize;
}

#[cfg(target_arch = "x86_64")]
fn get_regs(thread: &Arc<Thread>, t: &Tracee) -> LxResult<regs::UserRegs> {
    let orig = t.state().orig_syscall;
    thread
        .with_context(|ctx| regs::to_user(&frame_of(ctx.general()), orig))
        .map_err(|_| LxError::ESRCH)
}

#[cfg(target_arch = "x86_64")]
fn set_regs(thread: &Arc<Thread>, t: &Tracee, u: &regs::UserRegs) -> LxResult<()> {
    let orig = thread
        .with_context(|ctx| {
            let mut f = frame_of(ctx.general());
            let orig = regs::from_user(&mut f, u)?;
            put_frame(ctx.general_mut(), &f);
            Some(orig)
        })
        .map_err(|_| LxError::ESRCH)?
        .ok_or(LxError::EIO)?;
    t.state().orig_syscall = orig;
    Ok(())
}

#[cfg(target_arch = "x86_64")]
fn get_fpregs(thread: &Arc<Thread>) -> LxResult<[u8; regs::FPREGS_SIZE]> {
    thread
        .with_context(|ctx| {
            let mut out = [0u8; regs::FPREGS_SIZE];
            out.copy_from_slice(&ctx.extended_state()[..regs::FPREGS_SIZE]);
            out
        })
        .map_err(|_| LxError::ESRCH)
}

#[cfg(target_arch = "x86_64")]
fn set_fpregs(thread: &Arc<Thread>, fp: &[u8]) -> LxResult<()> {
    thread
        .with_context(|ctx| {
            let area = ctx.extended_state_mut();
            area[..regs::FPREGS_SIZE].copy_from_slice(&fp[..regs::FPREGS_SIZE]);
            // MXCSR's reserved bits are a #GP at the next FXRSTOR/XRSTOR.
            let mxcsr = u32::from_le_bytes([area[24], area[25], area[26], area[27]]) & 0xffff;
            area[24..28].copy_from_slice(&mxcsr.to_le_bytes());
            // The legacy region (x87 + SSE) is now what the thread has:
            // XSTATE_BV says so to XRSTOR.
            if kernel_hal::context::UserContext::xsave_components() != 0 {
                area[512] |= 0b11;
            }
        })
        .map_err(|_| LxError::ESRCH)
}

/// The registers a call takes its arguments in, in order.
fn arg_regs(ctx: &UserContext) -> [usize; 6] {
    let g = ctx.general();
    #[cfg(target_arch = "x86_64")]
    return [g.rdi, g.rsi, g.rdx, g.r10, g.r8, g.r9];
    #[cfg(target_arch = "aarch64")]
    return [g.x0, g.x1, g.x2, g.x3, g.x4, g.x5];
    #[cfg(target_arch = "riscv64")]
    return [g.a0, g.a1, g.a2, g.a3, g.a4, g.a5];
}

fn set_arg_regs(ctx: &mut UserContext, a: [usize; 6]) {
    let g = ctx.general_mut();
    #[cfg(target_arch = "x86_64")]
    {
        [g.rdi, g.rsi, g.rdx, g.r10, g.r8, g.r9] = a;
    }
    #[cfg(target_arch = "aarch64")]
    {
        [g.x0, g.x1, g.x2, g.x3, g.x4, g.x5] = a;
    }
    #[cfg(target_arch = "riscv64")]
    {
        [g.a0, g.a1, g.a2, g.a3, g.a4, g.a5] = a;
    }
}

/// The kind of syscall stop `t` is in (`ptrace_get_syscall_info_op`).
fn syscall_info_op(t: &Tracee) -> u8 {
    match t.state().stop {
        Some(StopKind::SyscallEntry) => OP_ENTRY,
        Some(StopKind::SyscallExit) => OP_EXIT,
        Some(StopKind::Event(ptrace::event::SECCOMP)) => OP_SECCOMP,
        _ => OP_NONE,
    }
}

/// `struct ptrace_syscall_info` of the stop `t` is in, as long as Linux
/// says it is (`ptrace_get_syscall_info`), from the registers as they are
/// now: a tracer that changed them sees the call it will make.
fn syscall_info(thread: &Arc<Thread>, t: &Tracee) -> LxResult<Vec<u8>> {
    let op = syscall_info_op(t);
    #[cfg_attr(target_arch = "riscv64", allow(unused_variables))]
    let (orig, arg0, ret_data) = {
        let s = t.state();
        (s.orig_syscall, s.orig_arg0, s.event_msg as u32)
    };
    let (ip, sp, info) = thread
        .with_context(|ctx| {
            #[cfg_attr(target_arch = "x86_64", allow(unused_mut))]
            let mut args = arg_regs(ctx).map(|a| a as u64);
            // aarch64 and riscv64 tell the first argument as `orig_x0`
            // (`orig_a0`), the one the call came with or a
            // `PTRACE_SET_SYSCALL_INFO` gave it: `x0` is the answer's
            // register too, `-ENOSYS` once the call is skipped.
            #[cfg(not(target_arch = "x86_64"))]
            {
                args[0] = arg0;
            }
            // riscv64: the number is `a7` itself, and the first argument
            // `orig_a0`, since `a0` reads `-ENOSYS` (`syscall_get_nr`,
            // `syscall_get_arguments`).
            #[cfg(target_arch = "riscv64")]
            let nr = ctx.general().a7 as isize as i64;
            #[cfg(not(target_arch = "riscv64"))]
            let nr = orig;
            #[cfg(target_arch = "x86_64")]
            let _ = arg0;
            let info = linux_object::process::ptrace::SyscallInfo {
                nr: nr as u64,
                args,
                rval: ctx.get_field(UserContextField::ReturnValue) as isize as i64,
            };
            (
                ctx.get_field(UserContextField::InstrPointer) as u64,
                ctx.get_field(UserContextField::StackPointer) as u64,
                info,
            )
        })
        .map_err(|_| LxError::ESRCH)?;
    Ok(syscall_info_bytes(op, ip, sp, &info, ret_data))
}

/// `sizeof(struct ptrace_syscall_info)`.
const SYSCALL_INFO_SIZE: usize = 88;

/// `MAX_ERRNO`: an error return is in `-MAX_ERRNO..=-1`.
const MAX_ERRNO: i64 = 4095;

/// `PTRACE_SET_SYSCALL_INFO` (`ptrace_set_syscall_info`): the call of the
/// syscall stop `t` is in, as the `size`-byte `struct ptrace_syscall_info`
/// at `data` says. The kind of stop (`op`) is not one a tracer changes,
/// and the reserved fields must be zero.
fn set_syscall_info(thread: &Arc<Thread>, t: &Tracee, size: usize, data: usize) -> SysResult {
    if size < SYSCALL_INFO_SIZE {
        return Err(LxError::EINVAL);
    }
    let b = UserInPtr::<u8>::from(data).read_array(SYSCALL_INFO_SIZE)?;
    let word = |at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
    let (op, reserved, flags) = (b[0], b[1], u16::from_le_bytes([b[2], b[3]]));
    if reserved != 0 || flags != 0 || op != syscall_info_op(t) {
        return Err(LxError::EINVAL);
    }
    match op {
        OP_ENTRY | OP_SECCOMP => {
            if op == OP_SECCOMP && b[84..88] != [0; 4] {
                return Err(LxError::EINVAL);
            }
            let nr = word(24);
            if nr as i32 as i64 as u64 != nr {
                return Err(LxError::ERANGE);
            }
            let nr = nr as i32;
            let args: [usize; 6] = core::array::from_fn(|i| word(32 + 8 * i) as usize);
            set_syscall_nr(thread, t, nr)?;
            // A call set to -1 is skipped, and its arguments are not
            // written: on the architectures that answer in the register of
            // the first one, they would clobber the answer.
            if nr != -1 {
                t.state().orig_arg0 = args[0] as u64;
                thread
                    .with_context(|ctx| set_arg_regs(ctx, args))
                    .map_err(|_| LxError::ESRCH)?;
            }
            Ok(0)
        }
        OP_EXIT => {
            let rval = word(24) as i64;
            if b[32] != 0 && !(-MAX_ERRNO..0).contains(&rval) {
                return Err(LxError::ERANGE);
            }
            thread
                .with_context(|ctx| ctx.set_field(UserContextField::ReturnValue, rval as usize))
                .map_err(|_| LxError::ESRCH)?;
            Ok(0)
        }
        _ => Err(LxError::EINVAL),
    }
}

/// `syscall_set_nr`: x86_64's `orig_rax`, aarch64's `syscallno` (with
/// `x0` set to `-ENOSYS` for a skipped call, whose answer it is),
/// riscv64's `a7`.
fn set_syscall_nr(thread: &Arc<Thread>, t: &Tracee, nr: i32) -> LxResult<()> {
    t.state().orig_syscall = nr as i64;
    #[cfg(target_arch = "aarch64")]
    if nr == -1 {
        const ENOSYS: isize = 38;
        thread
            .with_context(|ctx| ctx.set_field(UserContextField::ReturnValue, -ENOSYS as usize))
            .map_err(|_| LxError::ESRCH)?;
    }
    #[cfg(target_arch = "riscv64")]
    thread
        .with_context(|ctx| ctx.general_mut().a7 = nr as isize as usize)
        .map_err(|_| LxError::ESRCH)?;
    #[cfg(target_arch = "x86_64")]
    let _ = thread;
    Ok(())
}

const OP_NONE: u8 = 0;
const OP_ENTRY: u8 = 1;
const OP_EXIT: u8 = 2;
const OP_SECCOMP: u8 = 3;

/// The bytes of `struct ptrace_syscall_info` for a stop of kind `op`,
/// as long as Linux makes them: 80 at an entry, 84 at a seccomp stop
/// (`ret_data` too), 33 at an exit, the
/// 24-byte header (`op`, `arch`, `instruction_pointer`, `stack_pointer`)
/// at any other stop.
fn syscall_info_bytes(
    op: u8,
    ip: u64,
    sp: u64,
    info: &linux_object::process::ptrace::SyscallInfo,
    ret_data: u32,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(88);
    out.push(op);
    out.extend_from_slice(&[0; 3]);
    out.extend_from_slice(&AUDIT_ARCH.to_le_bytes());
    out.extend_from_slice(&ip.to_le_bytes());
    out.extend_from_slice(&sp.to_le_bytes());
    match op {
        OP_ENTRY | OP_SECCOMP => {
            out.extend_from_slice(&info.nr.to_le_bytes());
            for a in info.args {
                out.extend_from_slice(&a.to_le_bytes());
            }
            if op == OP_SECCOMP {
                out.extend_from_slice(&ret_data.to_le_bytes());
            }
        }
        OP_EXIT => {
            out.extend_from_slice(&info.rval.to_le_bytes());
            let is_error = (-4095..0).contains(&info.rval) as u8;
            out.push(is_error);
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use linux_object::process::ptrace::SyscallInfo;

    #[test]
    fn syscall_info_is_as_long_as_linux_makes_it() {
        let info = SyscallInfo {
            nr: 39,
            args: [1, 2, 3, 4, 5, 6],
            rval: -2,
        };
        let entry = syscall_info_bytes(OP_ENTRY, 0x401000, 0x7ff0, &info, 0);
        assert_eq!(entry.len(), 80);
        assert_eq!(entry[0], OP_ENTRY);
        assert_eq!(&entry[4..8], &AUDIT_ARCH.to_le_bytes());
        assert_eq!(&entry[8..16], &0x401000u64.to_le_bytes());
        assert_eq!(&entry[24..32], &39u64.to_le_bytes());
        assert_eq!(&entry[72..80], &6u64.to_le_bytes());
        let exit = syscall_info_bytes(OP_EXIT, 0, 0, &info, 0);
        assert_eq!(exit.len(), 33);
        assert_eq!(&exit[24..32], &(-2i64).to_le_bytes());
        assert_eq!(exit[32], 1, "-ENOENT is an error");
        assert_eq!(syscall_info_bytes(OP_NONE, 0, 0, &info, 0).len(), 24);
        let seccomp = syscall_info_bytes(OP_SECCOMP, 0, 0, &info, 0xabcd);
        assert_eq!(seccomp.len(), 84);
        assert_eq!(&seccomp[80..84], &0xabcdu32.to_le_bytes());
    }

    #[test]
    fn a_resume_signal_past_the_last_is_eio() {
        assert_eq!(resume_signal(0).unwrap(), 0);
        assert_eq!(resume_signal(64).unwrap(), 64);
        assert!(matches!(resume_signal(65), Err(LxError::EIO)));
    }
}
