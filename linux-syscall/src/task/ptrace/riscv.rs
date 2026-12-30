//! riscv64's register requests: register sets only (`PTRACE_GETREGSET`,
//! `PTRACE_SETREGSET`), as on Linux. There is no single step on this
//! architecture: a debugger plants `ebreak`s. A tracer changes the call at
//! its entry stop through `a7`; the first argument, which `a0` no longer
//! holds there (it reads `-ENOSYS`), is `orig_a0`, out of its reach as on
//! Linux.

use super::*;
use kernel_hal::context::GeneralRegs;
use linux_object::process::ptrace::regs_riscv::{self as rv, UserRegs};

impl Syscall<'_> {
    pub(super) fn ptrace_regs(
        &mut self,
        thread: &Arc<Thread>,
        _t: &Arc<Tracee>,
        request: usize,
        addr: usize,
        data: usize,
    ) -> SysResult {
        match request {
            req::GETREGSET | req::SETREGSET => {
                let now: Vec<u8> = match addr {
                    NT_PRSTATUS => get_regs(thread)?.to_bytes().to_vec(),
                    NT_PRFPREG => get_fpregs(thread)?.to_vec(),
                    _ => return Err(LxError::EINVAL),
                };
                regset(request, data, 8, now, |bytes| match addr {
                    NT_PRSTATUS => {
                        let u = UserRegs::from_bytes(bytes).ok_or(LxError::EIO)?;
                        set_regs(thread, &u)
                    }
                    _ => set_fpregs(thread, bytes),
                })
            }
            _ => Err(LxError::EIO),
        }
    }
}

/// `x1`-`x31` of `g`, in order.
fn x_regs(g: &GeneralRegs) -> [usize; 31] {
    [
        g.ra, g.sp, g.gp, g.tp, g.t0, g.t1, g.t2, g.s0, g.s1, g.a0, g.a1, g.a2, g.a3, g.a4, g.a5,
        g.a6, g.a7, g.s2, g.s3, g.s4, g.s5, g.s6, g.s7, g.s8, g.s9, g.s10, g.s11, g.t3, g.t4, g.t5,
        g.t6,
    ]
}

fn get_regs(thread: &Arc<Thread>) -> LxResult<UserRegs> {
    thread
        .with_context(|ctx| {
            let mut u = [0u64; 32];
            u[0] = ctx.get_field(UserContextField::InstrPointer) as u64;
            for (w, r) in u[1..].iter_mut().zip(x_regs(ctx.general())) {
                *w = r as u64;
            }
            UserRegs(u)
        })
        .map_err(|_| LxError::ESRCH)
}

fn set_regs(thread: &Arc<Thread>, u: &UserRegs) -> LxResult<()> {
    thread
        .with_context(|ctx| {
            let x: [usize; 31] = core::array::from_fn(|i| u.0[i + 1] as usize);
            let g = ctx.general_mut();
            [
                g.ra, g.sp, g.gp, g.tp, g.t0, g.t1, g.t2, g.s0, g.s1, g.a0, g.a1, g.a2, g.a3, g.a4,
                g.a5, g.a6, g.a7, g.s2, g.s3, g.s4, g.s5, g.s6, g.s7, g.s8, g.s9, g.s10, g.s11,
                g.t3, g.t4, g.t5, g.t6,
            ] = x;
            ctx.set_field(UserContextField::InstrPointer, u.0[0] as usize);
        })
        .map_err(|_| LxError::ESRCH)
}

fn get_fpregs(thread: &Arc<Thread>) -> LxResult<[u8; rv::FPREGS_SIZE]> {
    thread
        .with_context(|ctx| {
            let fp = ctx.fp_state();
            rv::fp_to_bytes(&fp.f.map(|f| f as u64), fp.fcsr as u32)
        })
        .map_err(|_| LxError::ESRCH)
}

fn set_fpregs(thread: &Arc<Thread>, bytes: &[u8]) -> LxResult<()> {
    let (f, fcsr) = rv::fp_from_bytes(bytes).ok_or(LxError::EIO)?;
    thread
        .with_context(|ctx| {
            let fp = ctx.fp_state_mut();
            fp.f = f.map(|v| v as usize);
            // Only the rounding mode and the accrued flags are `fcsr`.
            fp.fcsr = (fcsr & 0xff) as usize;
        })
        .map_err(|_| LxError::ESRCH)
}
