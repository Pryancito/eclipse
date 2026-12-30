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
//! The register requests, the single step and `PTRACE_GET_SYSCALL_INFO`
//! are x86_64's only so far: on aarch64 and riscv64 they are `EIO`, and
//! the numbers and helpers they use are left unused there.
#![cfg_attr(not(target_arch = "x86_64"), allow(dead_code, unused_imports))]

use super::*;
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
    pub const GETSIGMASK: usize = 0x420a;
    pub const SETSIGMASK: usize = 0x420b;
    pub const GET_SYSCALL_INFO: usize = 0x420e;
}

/// `NT_PRSTATUS` and `NT_PRFPREG`, the register sets `PTRACE_GETREGSET`
/// knows.
const NT_PRSTATUS: usize = 1;
const NT_PRFPREG: usize = 2;

/// `AUDIT_ARCH_X86_64`.
const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;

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
        ) || !linux_object::landlock::may_ptrace_process(&target)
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
        let options = if seize { data as u32 } else { 0 };
        let t = ptrace::attach(thread, self.zircon_process().id(), seize, options)?;
        t.state().cap_at_attach = creds.capable(linux_object::process::CAP_SYS_PTRACE);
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
                let v = UserInPtr::<u64>::from(data).read()?;
                let mut mask = linux_object::signal::Sigset::new(v as _);
                mask.remove(LinuxSignal::SIGKILL);
                mask.remove(LinuxSignal::SIGSTOP);
                thread.lock_linux().set_signal_mask(mask);
                Ok(0)
            }
            super::sud::PTRACE_GET_CONFIG => super::sud::ptrace_get_config(thread, addr, data),
            super::sud::PTRACE_SET_CONFIG => super::sud::ptrace_set_config(thread, addr, data),
            _ => self.ptrace_regs(thread, t, request, addr, data),
        }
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
            req::GET_SYSCALL_INFO => {
                let bytes = syscall_info(thread, t)?;
                let n = addr.min(bytes.len());
                UserOutPtr::<u8>::from(data).write_array(&bytes[..n])?;
                Ok(bytes.len())
            }
            _ => Err(LxError::EIO),
        }
    }

    #[cfg(not(target_arch = "x86_64"))]
    fn ptrace_regs(
        &mut self,
        _thread: &Arc<Thread>,
        _t: &Arc<Tracee>,
        _request: usize,
        _addr: usize,
        _data: usize,
    ) -> SysResult {
        Err(LxError::EIO)
    }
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
    #[cfg(not(target_arch = "x86_64"))]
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

/// `struct ptrace_syscall_info` of the stop `t` is in, as long as Linux
/// says it is (`ptrace_get_syscall_info`).
#[cfg(target_arch = "x86_64")]
fn syscall_info(thread: &Arc<Thread>, t: &Tracee) -> LxResult<Vec<u8>> {
    let (stop, info) = {
        let s = t.state();
        (s.stop, s.syscall)
    };
    let (ip, sp) = thread
        .with_context(|ctx| (ctx.general().rip as u64, ctx.general().rsp as u64))
        .map_err(|_| LxError::ESRCH)?;
    let op = match stop {
        Some(StopKind::SyscallEntry) => OP_ENTRY,
        Some(StopKind::SyscallExit) => OP_EXIT,
        _ => OP_NONE,
    };
    Ok(syscall_info_bytes(op, ip, sp, &info))
}

const OP_NONE: u8 = 0;
const OP_ENTRY: u8 = 1;
const OP_EXIT: u8 = 2;

/// The bytes of `struct ptrace_syscall_info` for a stop of kind `op`,
/// as long as Linux makes them: 80 at an entry, 33 at an exit, the
/// 24-byte header (`op`, `arch`, `instruction_pointer`, `stack_pointer`)
/// at any other stop.
fn syscall_info_bytes(
    op: u8,
    ip: u64,
    sp: u64,
    info: &linux_object::process::ptrace::SyscallInfo,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(88);
    out.push(op);
    out.extend_from_slice(&[0; 3]);
    out.extend_from_slice(&AUDIT_ARCH_X86_64.to_le_bytes());
    out.extend_from_slice(&ip.to_le_bytes());
    out.extend_from_slice(&sp.to_le_bytes());
    match op {
        OP_ENTRY => {
            out.extend_from_slice(&info.nr.to_le_bytes());
            for a in info.args {
                out.extend_from_slice(&a.to_le_bytes());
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
        let entry = syscall_info_bytes(OP_ENTRY, 0x401000, 0x7ff0, &info);
        assert_eq!(entry.len(), 80);
        assert_eq!(entry[0], OP_ENTRY);
        assert_eq!(&entry[4..8], &0xc000_003eu32.to_le_bytes());
        assert_eq!(&entry[8..16], &0x401000u64.to_le_bytes());
        assert_eq!(&entry[24..32], &39u64.to_le_bytes());
        assert_eq!(&entry[72..80], &6u64.to_le_bytes());
        let exit = syscall_info_bytes(OP_EXIT, 0, 0, &info);
        assert_eq!(exit.len(), 33);
        assert_eq!(&exit[24..32], &(-2i64).to_le_bytes());
        assert_eq!(exit[32], 1, "-ENOENT is an error");
        assert_eq!(syscall_info_bytes(OP_NONE, 0, 0, &info).len(), 24);
    }

    #[test]
    fn a_resume_signal_past_the_last_is_eio() {
        assert_eq!(resume_signal(0).unwrap(), 0);
        assert_eq!(resume_signal(64).unwrap(), 64);
        assert!(matches!(resume_signal(65), Err(LxError::EIO)));
    }
}
