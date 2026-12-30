//! A thread's x86 I/O port rights, `ioperm(2)` and `iopl(2)`
//! (`arch/x86/kernel/ioport.c`).
//!
//! Per thread, like Linux's `thread_struct.io_bitmap` and `iopl_emul`:
//! every new task, thread or process, starts with its creator's
//! (`copy_thread` -> `io_bitmap_share`), and `execve` keeps them (the man
//! page: "useful for giving port access permissions to unprivileged
//! programs"). The bitmap is shared with the children until one of them
//! changes it. `iopl(3)` is emulated with "every port" and never touches
//! `RFLAGS.IOPL`, so `cli`/`sti` still fault, as on Linux since 5.5.

use alloc::sync::Arc;
use kernel_hal::ioport::{IoBitmap, NoMemory, IO_BITMAP_BITS, SEQ_ALL, SEQ_NONE};

use crate::error::{LxError, LxResult};

/// See the module documentation.
#[derive(Clone, Debug, Default)]
pub struct IoPerm {
    bitmap: Option<Arc<IoBitmap>>,
    /// The emulated IOPL, 0 to 3; only 3 grants anything.
    iopl: u8,
}

impl IoPerm {
    /// What the CPU is to load for this thread: [`SEQ_NONE`], [`SEQ_ALL`]
    /// or the bitmap's sequence number.
    pub fn seq(&self) -> u64 {
        if self.iopl == 3 {
            SEQ_ALL
        } else {
            self.bitmap.as_ref().map_or(SEQ_NONE, |b| b.seq())
        }
    }

    /// The bitmap, for the CPU to copy.
    pub fn bitmap(&self) -> Option<Arc<IoBitmap>> {
        self.bitmap.clone()
    }

    /// The emulated IOPL.
    pub fn iopl(&self) -> u8 {
        self.iopl
    }

    /// `ioperm(from, num, turn_on)`, with `rawio` saying whether the caller
    /// holds `CAP_SYS_RAWIO`. Taking ports away needs no privilege.
    pub fn ioperm(&mut self, from: usize, num: usize, turn_on: bool, rawio: bool) -> LxResult {
        match from.checked_add(num) {
            Some(end) if end > from && end <= IO_BITMAP_BITS => {}
            _ => return Err(LxError::EINVAL),
        }
        if turn_on && !rawio {
            return Err(LxError::EPERM);
        }
        IoBitmap::set_range(&mut self.bitmap, from, num, turn_on)
            .map_err(|NoMemory| LxError::ENOMEM)
    }

    /// `iopl(level)`: raising it needs `CAP_SYS_RAWIO`, keeping or lowering
    /// it does not.
    pub fn set_iopl(&mut self, level: usize, rawio: bool) -> LxResult {
        if level > 3 {
            return Err(LxError::EINVAL);
        }
        let level = level as u8;
        if level > self.iopl && !rawio {
            return Err(LxError::EPERM);
        }
        self.iopl = level;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// LTP ioperm02: a range past the last port is `EINVAL`, checked
    /// before the privilege; ioperm01: the last ports below 1024 work.
    #[test]
    fn ioperm_checks_the_range_then_the_privilege() {
        let mut io = IoPerm::default();
        assert_eq!(io.ioperm(65534, 3, true, false), Err(LxError::EINVAL));
        assert_eq!(io.ioperm(65533, 3, true, false), Err(LxError::EPERM));
        assert_eq!(io.ioperm(5, 0, true, true), Err(LxError::EINVAL));
        assert_eq!(io.ioperm(usize::MAX, 2, true, true), Err(LxError::EINVAL));
        assert_eq!(io.ioperm(1021, 3, true, true), Ok(()));
        assert!(io.seq() > SEQ_ALL);
        // Taking away is open to anyone.
        assert_eq!(io.ioperm(1021, 3, false, false), Ok(()));
        assert_eq!(io.seq(), SEQ_NONE);
    }

    /// LTP iopl01/02 and kselftest `iopl.c`: 0..=3 for root, `EINVAL`
    /// above, `EPERM` to go up without the capability, and an unprivileged
    /// thread already at 3 may stay there or come down.
    #[test]
    fn iopl_levels() {
        let mut io = IoPerm::default();
        for level in 0..4 {
            assert_eq!(io.set_iopl(level, true), Ok(()));
        }
        assert_eq!(io.seq(), SEQ_ALL);
        assert_eq!(io.set_iopl(4, true), Err(LxError::EINVAL));
        assert_eq!(io.set_iopl(3, false), Ok(()));
        assert_eq!(io.set_iopl(0, false), Ok(()));
        assert_eq!(io.seq(), SEQ_NONE);
        assert_eq!(io.set_iopl(1, false), Err(LxError::EPERM));
        assert_eq!(io.set_iopl(3, false), Err(LxError::EPERM));
    }

    /// kselftest `iopl.c`: back from 3, the `ioperm` bitmap is what
    /// counts again.
    #[test]
    fn iopl_3_covers_the_bitmap_and_dropping_it_brings_it_back() {
        let mut io = IoPerm::default();
        io.ioperm(0x80, 1, true, true).unwrap();
        let seq = io.seq();
        io.set_iopl(3, true).unwrap();
        assert_eq!(io.seq(), SEQ_ALL);
        io.set_iopl(0, true).unwrap();
        assert_eq!(io.seq(), seq);
    }
}
