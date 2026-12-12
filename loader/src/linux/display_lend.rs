//! `eclipse_display_lend`: the kernel's display, for the driver in userspace
//! of a virtio GPU (`udrv-virtio-gpu`) to scan out.
//!
//! The kernel sets the framebuffer aside once, at the first driver's mode,
//! and registers it as a display of its own
//! (`zcore_drivers::display::LentDisplay`): its console and its software KMS
//! draw in it as in any framebuffer, and each flush fires a virtual interrupt
//! the driver waits on, to send what was drawn to the device. The memory is
//! the kernel's, so it outlives the driver; the next one is lent the same.

use alloc::sync::Arc;
use kernel_hal::drivers::display::LentDisplay;
use kernel_hal::drivers::prelude::{ColorFormat, DisplayInfo};
use lock::Mutex;
use zircon_object::dev::Interrupt;
use zircon_object::object::{Handle, Rights};
use zircon_object::task::Process;
use zircon_object::vm::{pages, MMUFlags, VmObject};
use zircon_object::{ZxError, ZxResult};

/// `eclipse_display_lend(width, height, out)`: lend this process the
/// kernel's display, `width` × `height` pixels of 32 bits (BGRA in memory,
/// a row right after another), and write to `out` two `u32`: a handle to
/// its memory (contiguous; to be pinned through the device's BTI) and one to
/// a virtual interrupt the kernel fires each time it wants what it drew
/// shown. The first call sets the mode; a later one (the next driver) must
/// ask for the same, and is lent the same memory, with a new interrupt that
/// the previous driver's no longer is.
///
/// `ACCESS_DENIED` to a process that holds no virtio GPU; `INVALID_ARGS` for
/// a mode of no pixels, of more than 8192 on a side, or not the first's, and
/// for an `out` that cannot be written; `NO_MEMORY` when the memory cannot
/// be found.
pub const ECLIPSE_DISPLAY_LEND: u32 = super::ECLIPSE_GATEWAY_EXT + 32;

/// The largest side of a lent mode.
const MAX_SIDE: usize = 8192;

/// The display lent, once there is one.
struct Lent {
    width: usize,
    height: usize,
    memory: Arc<VmObject>,
    display: Arc<LentDisplay>,
    /// Whether the kernel's console and software KMS were given it: on the
    /// first call that handed it over, which need not be the first call.
    added: bool,
}

static LENT: Mutex<Option<Lent>> = Mutex::new(None);

/// Whether `width` × `height` is a mode that can be lent.
fn mode_ok(width: usize, height: usize) -> bool {
    (1..=MAX_SIDE).contains(&width) && (1..=MAX_SIDE).contains(&height)
}

pub(super) fn display_lend(proc: &Arc<Process>, args: &[usize; 6]) -> ZxResult {
    if !super::device_claim::holds_kind(proc, kernel_hal::drivers::user::VIRTIO_GPU) {
        return Err(ZxError::ACCESS_DENIED);
    }
    let (width, height, out) = (args[0], args[1], args[2]);
    if !mode_ok(width, height) {
        return Err(ZxError::INVALID_ARGS);
    }
    let irq = Interrupt::new_virtual();
    let mut lent = LENT.lock();
    if lent.is_none() {
        let bytes = width * height * 4;
        let memory = VmObject::new_contiguous(pages(bytes), 12).map_err(|_| ZxError::NO_MEMORY)?;
        let paddr = memory.commit_page(0, MMUFlags::READ)?;
        let vaddr = kernel_hal::mem::phys_to_virt(paddr);
        let info = DisplayInfo {
            width: width as u32,
            height: height as u32,
            pitch: (width * 4) as u32,
            format: ColorFormat::ARGB8888,
            fb_base_vaddr: vaddr,
            fb_size: bytes,
        };
        // SAFETY: contiguous memory, mapped in the kernel's window of all
        // memory for good, and kept from being freed by `memory`, which is
        // held here for good.
        let display = Arc::new(unsafe { LentDisplay::new(info) });
        *lent = Some(Lent {
            width,
            height,
            memory,
            display,
            added: false,
        });
    }
    let l = lent.as_ref().unwrap();
    if (l.width, l.height) != (width, height) {
        return Err(ZxError::INVALID_ARGS);
    }
    let fire = irq.clone();
    l.display.set_flush(Some(Arc::new(move || {
        let _ = fire.trigger(kernel_hal::timer::timer_now().as_nanos() as i64);
    })));
    let handles = [
        proc.add_handle(Handle::new(l.memory.clone(), Rights::DEFAULT_VMO))?,
        proc.add_handle(Handle::new(irq, Rights::DEFAULT_INTERRUPT))?,
    ];
    let display = l.display.clone();
    drop(lent);
    let written = kernel_hal::user::UserOutPtr::<u32>::from(out).write_array(&handles);
    if written.is_err() {
        for h in handles {
            let _ = proc.remove_handle(h);
        }
        return Err(ZxError::INVALID_ARGS);
    }
    // Not on the call that set the mode aside but on the first that lent
    // it: a first call that failed after that (a bad `out`, a driver on its
    // way out) left the display set aside and never added, for good.
    let add = LENT
        .lock()
        .as_mut()
        .is_some_and(|l| !core::mem::replace(&mut l.added, true));
    if add {
        // The kernel's console and software KMS find it from now on.
        kernel_hal::drivers::add_lent_display(display);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mode_has_pixels_and_no_side_past_8192() {
        assert!(mode_ok(1280, 800));
        assert!(mode_ok(8192, 8192));
        assert!(!mode_ok(0, 800));
        assert!(!mode_ok(1280, 0));
        assert!(!mode_ok(8193, 800));
    }
}
