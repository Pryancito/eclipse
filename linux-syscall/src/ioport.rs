//! `ioperm(2)` and `iopl(2)` (x86 only), and what the way back to user mode
//! does for a thread that holds port rights (see
//! [`linux_object::thread::ioperm`] and [`kernel_hal::ioport`]).

use super::*;
use linux_object::process::CAP_SYS_RAWIO;
use linux_object::thread::{LinuxThreadExt, ThreadExt};
use zircon_object::task::Thread;

/// On the way to user mode, as part of [`rseq_before_user`] (which already
/// has the thread's [`LinuxThreadExt`] in hand): give the trip out the
/// thread's port rights. A thread with none, nearly all of them, costs one
/// atomic load. The caller enters user mode next, on this CPU, or calls
/// [`kernel_hal::ioport::disarm`].
///
/// [`rseq_before_user`]: crate::rseq_before_user
#[inline(always)]
pub(crate) fn arm_for(thread: &Thread, ext: &LinuxThreadExt) {
    let seq = ext.io_seq();
    if seq != kernel_hal::ioport::SEQ_NONE {
        arm(thread, seq);
    }
}

#[cold]
#[inline(never)]
fn arm(thread: &Thread, seq: u64) {
    kernel_hal::ioport::arm(seq, || thread.lock_linux().ioports.bitmap());
}

impl Syscall<'_> {
    /// `ioperm(from, num, turn_on)`: grant or take away this thread's
    /// access to ports `from..from + num`.
    pub fn sys_ioperm(&self, from: usize, num: usize, turn_on: usize) -> SysResult {
        info!("ioperm: from={:#x}, num={}, turn_on={}", from, num, turn_on);
        if !kernel_hal::ioport::SUPPORTED {
            return Err(LxError::ENOSYS);
        }
        let turn_on = turn_on != 0;
        // Asked only when it matters, so a refusal is logged only for a
        // grant: taking ports away is open to anyone.
        let end_ok = from
            .checked_add(num)
            .is_some_and(|end| end > from && end <= kernel_hal::ioport::IO_BITMAP_BITS);
        let rawio = turn_on && end_ok && self.linux_process().capable(CAP_SYS_RAWIO);
        self.thread
            .lock_linux()
            .ioports
            .ioperm(from, num, turn_on, rawio)?;
        Ok(0)
    }

    /// `iopl(level)`: with 3, every port; never `RFLAGS.IOPL` itself.
    pub fn sys_iopl(&self, level: usize) -> SysResult {
        info!("iopl: level={}", level);
        if !kernel_hal::ioport::SUPPORTED {
            return Err(LxError::ENOSYS);
        }
        let current = self.thread.lock_linux().ioports.iopl() as usize;
        let rawio = level <= 3 && level > current && self.linux_process().capable(CAP_SYS_RAWIO);
        self.thread.lock_linux().ioports.set_iopl(level, rawio)?;
        Ok(0)
    }
}
