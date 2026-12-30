//! The `int3` of a uprobe (or of its uretprobe trampoline), answered before
//! it becomes a `SIGTRAP` (`uprobe_pre_sstep_notifier`, from `do_int3`):
//! [`linux_object::uprobe::breakpoint`] counts the hit and moves the
//! thread on; the trap is the thread's only when no probe is there.

use super::*;
use kernel_hal::user::{UserInPtr, UserOutPtr};
use linux_object::uprobe::{self, Frame, UserMem};

/// The trapped thread's own address space, through the user-copy paths.
struct Own;

impl UserMem for Own {
    fn read(&self, addr: usize, buf: &mut [u8]) -> bool {
        match UserInPtr::<u8>::from(addr).read_array(buf.len()) {
            Ok(v) => {
                buf.copy_from_slice(&v);
                true
            }
            Err(_) => false,
        }
    }
    fn write(&self, addr: usize, buf: &[u8]) -> bool {
        UserOutPtr::<u8>::from(addr).write_array(buf).is_ok()
    }
}

/// Whether the breakpoint `ctx` trapped on was a probe's; `ctx` then goes
/// on where the probe sends it.
pub(super) fn hit(thread: &CurrentThread, ctx: &mut UserContext) -> bool {
    if !uprobe::any() || ctx.is_compat32() {
        return false;
    }
    let g = ctx.general();
    let mut frame = Frame {
        rip: g.rip,
        rsp: g.rsp,
        rflags: g.rflags as u64,
    };
    if !uprobe::breakpoint(&thread.proc().vmar(), thread.id(), &mut frame, &Own) {
        return false;
    }
    let g = ctx.general_mut();
    g.rip = frame.rip;
    g.rsp = frame.rsp;
    true
}
