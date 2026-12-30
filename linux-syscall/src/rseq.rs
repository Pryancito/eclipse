//! `rseq(2)`: the system call, and what the way back to user mode does for
//! a thread that has registered (see [`linux_object::thread::rseq`]).

use super::*;
use linux_object::thread::rseq::{
    fixup, offset, rseq_request, Fixup, RseqArea, RseqCs, RseqRequest, RSEQ_CPU_ID_UNINITIALIZED,
};
use linux_object::thread::ThreadExt;
use zircon_object::task::Thread;

/// Where user addresses end, which no part of a critical section may reach.
const TASK_SIZE: u64 = 0x0000_8000_0000_0000;

/// Write the CPU numbers into a registered `struct rseq`
/// (`rseq_update_cpu_node_id`): `cpu_id_start` and `cpu_id` the CPU,
/// `node_id` 0 (there is one memory node), and `mm_cid` the CPU too, which
/// is below the number of CPUs as a concurrency id must be.
///
/// Two stores of two words each, the pairs the layout puts side by side
/// (`rseq_cs` and `flags` sit between them and are the program's): each
/// store asks the address space once, and on the way back to user mode
/// after every interrupt and signal four questions were a third of what
/// the delivery of a `SIGALRM` cost.
fn write_cpu(area: &RseqArea, cpu: u32) -> LxResult<()> {
    const _: () = assert!(offset::CPU_ID == offset::CPU_ID_START + 4);
    const _: () = assert!(offset::MM_CID == offset::NODE_ID + 4);
    let at = |off: usize| UserOutPtr::<u32>::from(area.addr + off);
    at(offset::CPU_ID_START).write_array(&[cpu, cpu])?;
    at(offset::NODE_ID).write_array(&[0, cpu])?;
    Ok(())
}

/// What the way back to user mode has to do to the thread after
/// [`rseq_before_user`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RseqResume {
    /// Go on where it was.
    Continue,
    /// Go on at this address, the abort handler of the section it was in.
    At(usize),
    /// Deliver `SIGSEGV`: the registration or the section is broken.
    Segv,
}

/// Run on the way back to user mode, as late as can be, where `ip` is
/// where the thread would resume. Costs two atomics for a thread with no
/// registration or nothing to do. When the thread was kicked
/// ([`LinuxThreadExt::rseq_kick`]: an interrupt or exception was taken in
/// user mode, a signal is about to be delivered, an `rseq` membarrier
/// asked) the critical section is looked at (`rseq_ip_fixup`); then, if
/// that happened or the thread is on another CPU than the one last
/// written, the CPU numbers are written.
///
/// It also arms this CPU's I/O bitmap for the thread
/// ([`kernel_hal::ioport`]): the caller goes to user mode right after, or,
/// on [`RseqResume::Segv`], calls [`kernel_hal::ioport::disarm`].
///
/// [`LinuxThreadExt::rseq_kick`]: linux_object::thread::LinuxThreadExt::rseq_kick
pub fn rseq_before_user(thread: &Arc<Thread>, ip: usize) -> RseqResume {
    let Some(ext) = thread.linux_ext() else {
        return RseqResume::Continue;
    };
    // The thread's `ioperm`/`iopl` ports, for this one trip out: here
    // because this is the last stop before it and already holds `ext`.
    crate::ioport::arm_for(thread, ext);
    if !ext.rseq_is_on() {
        return RseqResume::Continue;
    }
    let kicked = ext.take_rseq_kick();
    let cpu = kernel_hal::cpu::cpu_id() as u32;
    let moved = ext.rseq_cpu_moved(cpu);
    if !kicked && !moved {
        return RseqResume::Continue;
    }
    let Some(area) = thread.lock_linux().rseq else {
        return RseqResume::Continue;
    };
    let mut resume = RseqResume::Continue;
    if kicked {
        let cs_ptr = UserInPtr::<u64>::from(area.addr + offset::RSEQ_CS).read();
        let cs = match cs_ptr {
            Err(_) => Some(Err(())),
            Ok(0) => None,
            Ok(p) if p >= TASK_SIZE => Some(Err(())),
            Ok(p) => Some(
                UserInPtr::<RseqCs>::from(p as usize)
                    .read_unaligned()
                    .map_err(|_| ()),
            ),
        };
        // The signature sits just before the abort handler, wherever the
        // code put it: not necessarily on a 4-byte boundary.
        let decision = fixup(cs, ip, area.sig, TASK_SIZE, |at| {
            UserInPtr::<u32>::from(at as usize).read_unaligned().ok()
        });
        let clear = || UserOutPtr::<u64>::from(area.addr + offset::RSEQ_CS).write(0);
        resume = match decision {
            Fixup::Nothing => RseqResume::Continue,
            Fixup::Clear => match clear() {
                Ok(()) => RseqResume::Continue,
                Err(_) => RseqResume::Segv,
            },
            Fixup::Abort(to) => match clear() {
                Ok(()) => RseqResume::At(to),
                Err(_) => RseqResume::Segv,
            },
            Fixup::Segv => RseqResume::Segv,
        };
    }
    if write_cpu(&area, cpu).is_err() {
        resume = RseqResume::Segv;
    }
    resume
}

/// `MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ` for one thread of the caller's
/// process: it looks at its critical section before it next runs in user
/// mode, and its CPU numbers are written now -- what Linux's IPI makes the
/// thread do before the call returns. A thread running in user mode on
/// another CPU meanwhile is sent to its abort handler at its next
/// interrupt rather than before the call returns.
pub fn rseq_fence(thread: &Arc<Thread>) {
    let Some(ext) = thread.linux_ext() else {
        return;
    };
    if !ext.rseq_is_on() {
        return;
    }
    ext.rseq_kick();
    let area = thread.lock_linux().rseq;
    if let (Some(area), Some(cpu)) = (area, ext.rseq_last_cpu()) {
        // The caller shares the memory: the same address names the same
        // structure. A failed write is the thread's own to find out about.
        let _ = write_cpu(&area, cpu);
    }
}

impl Syscall<'_> {
    /// `rseq(2)`: register this thread's `struct rseq` at `addr`, or with
    /// `RSEQ_FLAG_UNREGISTER` take the registration away.
    pub fn sys_rseq(&self, addr: usize, len: u32, flags: u32, sig: u32) -> SysResult {
        info!(
            "rseq: addr={:#x}, len={}, flags={:#x}, sig={:#x}",
            addr, len, flags, sig
        );
        let current = self.thread.lock_linux().rseq;
        match rseq_request(current, addr, len, flags, sig)? {
            RseqRequest::Unregister => {
                // `rseq_reset_rseq_cpu_node_id`: what an unregistered
                // structure reads.
                let at = |off: usize| UserOutPtr::<u32>::from(addr + off);
                at(offset::CPU_ID_START).write(0)?;
                at(offset::CPU_ID).write(RSEQ_CPU_ID_UNINITIALIZED)?;
                at(offset::NODE_ID).write(0)?;
                at(offset::MM_CID).write(0)?;
                self.thread.lock_linux().rseq = None;
                Ok(0)
            }
            RseqRequest::Register(area) => {
                // `access_ok(rseq, rseq_len)`, and the CPU written now
                // rather than on the way out, which reads the same.
                UserInPtr::<u8>::from(addr).read_array(len as usize)?;
                write_cpu(&area, kernel_hal::cpu::cpu_id() as u32)?;
                self.thread.lock_linux().rseq = Some(area);
                if let Some(ext) = self.thread.linux_ext() {
                    ext.rseq_kick();
                }
                Ok(0)
            }
        }
    }
}
