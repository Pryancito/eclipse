//! aarch64's register requests: register sets only (`PTRACE_GETREGSET`,
//! `PTRACE_SETREGSET`), as on Linux, where `PTRACE_GETREGS` and
//! `PTRACE_PEEKUSER` are `EIO` on this architecture.

use super::*;
use core::convert::TryInto;
use linux_object::process::ptrace::regs_arm64::{self as arm, UserPtRegs};

/// The version of the debug architecture `NT_ARM_HW_BREAK` reports
/// (ARMv8), with no breakpoint or watchpoint register to lend.
const DEBUG_ARCH_V8: u32 = 0x6;

/// `sizeof(struct user_hwdebug_state)` with its 16 slots.
const HWDEBUG_SIZE: usize = 8 + 16 * 16;

impl Syscall<'_> {
    pub(super) fn ptrace_regs(
        &mut self,
        thread: &Arc<Thread>,
        t: &Arc<Tracee>,
        request: usize,
        addr: usize,
        data: usize,
    ) -> SysResult {
        match request {
            req::GETREGSET | req::SETREGSET => {
                let (elem, now): (usize, Vec<u8>) = match addr {
                    NT_PRSTATUS => (8, get_regs(thread)?.to_bytes().to_vec()),
                    NT_PRFPREG => (4, get_fpregs(thread)?.to_vec()),
                    arm::NT_ARM_TLS => (8, tpidr(thread)?.to_le_bytes().to_vec()),
                    arm::NT_ARM_SYSTEM_CALL => {
                        (4, (t.state().orig_syscall as i32).to_le_bytes().to_vec())
                    }
                    arm::NT_ARM_HW_BREAK | arm::NT_ARM_HW_WATCH => {
                        let mut v = alloc::vec![0u8; HWDEBUG_SIZE];
                        v[..4].copy_from_slice(&(DEBUG_ARCH_V8 << 8).to_le_bytes());
                        (4, v)
                    }
                    _ => return Err(LxError::EINVAL),
                };
                regset(request, data, elem, now, |bytes| match addr {
                    NT_PRSTATUS => {
                        let u = UserPtRegs::from_bytes(bytes).ok_or(LxError::EIO)?;
                        set_regs(thread, &u)
                    }
                    NT_PRFPREG => set_fpregs(thread, bytes),
                    arm::NT_ARM_TLS => {
                        let v = u64::from_le_bytes(bytes[..8].try_into().unwrap());
                        thread
                            .with_context(|ctx| {
                                ctx.set_field(UserContextField::ThreadPointer, v as usize)
                            })
                            .map_err(|_| LxError::ESRCH)
                    }
                    arm::NT_ARM_SYSTEM_CALL => {
                        let n = i32::from_le_bytes(bytes[..4].try_into().unwrap());
                        t.state().orig_syscall = n as i64;
                        Ok(())
                    }
                    // No register to set: only the header, which is read-only.
                    _ if bytes[8..].iter().all(|&b| b == 0) => Ok(()),
                    _ => Err(LxError::ENOSPC),
                })
            }
            _ => Err(LxError::EIO),
        }
    }
}

/// Set or clear PSTATE.SS for a single step: the CPU runs one instruction
/// and takes a software-step exception, and the kernel turns `MDSCR_EL1.SS`
/// on for a thread whose saved PSTATE.SS says so.
pub(super) fn set_single_step(thread: &Arc<Thread>, t: &Tracee, on: bool) {
    let ss = arm::PSTATE_SS as usize;
    let mut s = t.state();
    let _ = thread.with_context(|ctx| {
        let spsr = ctx.status_register();
        if on {
            ctx.set_status_register(spsr | ss);
            s.forced_tf = true;
        } else if s.forced_tf {
            ctx.set_status_register(spsr & !ss);
            s.forced_tf = false;
        }
    });
}

fn get_regs(thread: &Arc<Thread>) -> LxResult<UserPtRegs> {
    thread
        .with_context(|ctx| {
            let g = ctx.general();
            let x = [
                g.x0, g.x1, g.x2, g.x3, g.x4, g.x5, g.x6, g.x7, g.x8, g.x9, g.x10, g.x11, g.x12,
                g.x13, g.x14, g.x15, g.x16, g.x17, g.x18, g.x19, g.x20, g.x21, g.x22, g.x23, g.x24,
                g.x25, g.x26, g.x27, g.x28, g.x29, g.x30,
            ];
            UserPtRegs {
                regs: x.map(|r| r as u64),
                sp: ctx.get_field(UserContextField::StackPointer) as u64,
                pc: ctx.get_field(UserContextField::InstrPointer) as u64,
                pstate: ctx.status_register() as u64,
            }
        })
        .map_err(|_| LxError::ESRCH)
}

fn set_regs(thread: &Arc<Thread>, u: &UserPtRegs) -> LxResult<()> {
    thread
        .with_context(|ctx| {
            let r = u.regs.map(|v| v as usize);
            let g = ctx.general_mut();
            [
                g.x0, g.x1, g.x2, g.x3, g.x4, g.x5, g.x6, g.x7, g.x8, g.x9, g.x10, g.x11, g.x12,
                g.x13, g.x14, g.x15, g.x16, g.x17, g.x18, g.x19, g.x20, g.x21, g.x22, g.x23, g.x24,
                g.x25, g.x26, g.x27, g.x28, g.x29, g.x30,
            ] = r;
            ctx.set_field(UserContextField::StackPointer, u.sp as usize);
            ctx.set_field(UserContextField::InstrPointer, u.pc as usize);
            let old = ctx.status_register() as u64;
            ctx.set_status_register(arm::tracer_pstate(u.pstate, old) as usize);
        })
        .map_err(|_| LxError::ESRCH)
}

fn tpidr(thread: &Arc<Thread>) -> LxResult<u64> {
    thread
        .with_context(|ctx| ctx.get_field(UserContextField::ThreadPointer) as u64)
        .map_err(|_| LxError::ESRCH)
}

fn get_fpregs(thread: &Arc<Thread>) -> LxResult<[u8; arm::FPREGS_SIZE]> {
    thread
        .with_context(|ctx| {
            let fp = ctx.vector_state();
            arm::fpsimd_to_bytes(&fp.q, fp.fpsr as u32, fp.fpcr as u32)
        })
        .map_err(|_| LxError::ESRCH)
}

fn set_fpregs(thread: &Arc<Thread>, bytes: &[u8]) -> LxResult<()> {
    let (q, fpsr, fpcr) = arm::fpsimd_from_bytes(bytes).ok_or(LxError::EIO)?;
    thread
        .with_context(|ctx| {
            let fp = ctx.vector_state_mut();
            fp.q = q;
            fp.fpsr = fpsr as usize;
            fp.fpcr = fpcr as usize;
        })
        .map_err(|_| LxError::ESRCH)
}
