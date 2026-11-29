//! A display whose device is a driver in userspace's (`udrv-virtio-gpu`):
//! the framebuffer is memory the kernel set aside and lent that driver,
//! which scans it out; the kernel draws in it as in any other, and a flush
//! is a word to that driver ([`LentDisplay::set_flush`]) to show what was
//! drawn.
//!
//! The kernel's display list is never taken from (`kernel-hal`'s
//! `primary_display` is its first entry for good), so this one outlives its
//! driver: while there is none, what is drawn waits in the memory, and the
//! next driver is lent the same memory and shows it.

use alloc::sync::Arc;

use lock::Mutex;

use crate::prelude::{DisplayInfo, FrameBuffer};
use crate::scheme::{DisplayScheme, Scheme};
use crate::DeviceResult;

/// What a flush does: tell the driver of the moment.
pub type Flush = Arc<dyn Fn() + Send + Sync>;

/// See the module.
pub struct LentDisplay {
    info: DisplayInfo,
    flush: Mutex<Option<Flush>>,
}

impl LentDisplay {
    /// # Safety
    /// `info.fb_size` bytes at `info.fb_base_vaddr` are mapped here for good
    /// and are this display's: memory nothing else frees.
    pub unsafe fn new(info: DisplayInfo) -> Self {
        Self {
            info,
            flush: Mutex::new(None),
        }
    }

    /// What a flush does from now on: the driver lent the memory now
    /// (`None`: there is none).
    pub fn set_flush(&self, flush: Option<Flush>) {
        *self.flush.lock() = flush;
    }
}

impl Scheme for LentDisplay {
    fn name(&self) -> &str {
        "lent-display"
    }
}

impl DisplayScheme for LentDisplay {
    fn info(&self) -> DisplayInfo {
        self.info
    }

    fn fb(&self) -> FrameBuffer<'_> {
        // SAFETY: what `new` was promised.
        unsafe {
            FrameBuffer::from_raw_parts_mut(self.info.fb_base_vaddr as *mut u8, self.info.fb_size)
        }
    }

    fn need_flush(&self) -> bool {
        true
    }

    fn flush(&self) -> DeviceResult {
        // Not called under the lock: the word may wake the driver, which
        // runs on.
        let flush = self.flush.lock().clone();
        if let Some(f) = flush {
            f();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prelude::ColorFormat;
    use alloc::vec;
    use core::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn a_flush_tells_the_driver_of_the_moment_and_none_tells_nobody() {
        let mut mem = vec![0u8; 16 * 4 * 4];
        let info = DisplayInfo {
            width: 16,
            height: 4,
            pitch: 64,
            format: ColorFormat::ARGB8888,
            fb_base_vaddr: mem.as_mut_ptr() as usize,
            fb_size: mem.len(),
        };
        // SAFETY: `mem` outlives the display.
        let d = unsafe { LentDisplay::new(info) };
        assert!(d.need_flush());
        d.flush().unwrap();
        let told = Arc::new(AtomicUsize::new(0));
        let t = told.clone();
        d.set_flush(Some(Arc::new(move || {
            t.fetch_add(1, Ordering::Relaxed);
        })));
        d.flush().unwrap();
        d.flush().unwrap();
        assert_eq!(told.load(Ordering::Relaxed), 2);
        d.set_flush(None);
        d.flush().unwrap();
        assert_eq!(told.load(Ordering::Relaxed), 2);
        d.fb()[5] = 7;
        assert_eq!(mem[5], 7);
    }
}
