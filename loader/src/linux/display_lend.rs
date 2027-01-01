//! `eclipse_display_lend`: the kernel's display, for the driver in userspace
//! of a virtio GPU (`udrv-virtio-gpu`) to scan out.
//!
//! The kernel sets the framebuffer aside once, at the first driver's mode,
//! and registers it as a display of its own
//! (`zcore_drivers::display::LentDisplay`): its console and its software KMS
//! draw in it as in any framebuffer, and each flush fires a virtual interrupt
//! the driver waits on, to send what was drawn to the device. The memory is
//! the kernel's, so it outlives the driver; the next one is lent the same.
//!
//! # Who owns it
//!
//! One display, one owner at a time ([`Lease`]):
//!
//! - The display is one virtio GPU's: the index of the first that was lent
//!   it, for the rest of the boot. A process that holds another is refused
//!   (`ACCESS_DENIED`), so a second GPU's driver cannot take the screen
//!   from the first's.
//! - While a process holds the display, or is being lent it, nobody else is
//!   (`ALREADY_BOUND`), the same process asking again neither.
//! - A lend is reserved, then its handles are handed over, then it is
//!   confirmed, and only then does the flush fire the new interrupt: a lend
//!   that fails half-way (a bad `out`, a full handle table) leaves the
//!   display as it was.
//! - The owner's driver gone (`device_claim`'s `take_back`, before its
//!   device is claimable again), [`driver_gone`] stops the flush, destroys
//!   its interrupt and frees the display for the next driver.
//!
//! The memory is never freed: whatever device could not be reset and keeps
//! reading it reads the kernel's display, never memory given to another.
//! The driver gets it only to read and pin for reading: the kernel draws,
//! the device reads. What the kernel draws while the device reads may tear
//! for a frame, as in Linux's fbdev on a virtio GPU; nothing more is
//! guarded.

use alloc::sync::Arc;
use alloc::vec::Vec;
use kernel_hal::drivers::display::LentDisplay;
use kernel_hal::drivers::prelude::{ColorFormat, DisplayInfo};
use lock::Mutex;
use zircon_object::dev::Interrupt;
use zircon_object::object::{Handle, KernelObject, KoID, Rights};
use zircon_object::task::Process;
use zircon_object::vm::{pages, MMUFlags, VmObject};
use zircon_object::{ZxError, ZxResult};

/// `eclipse_display_lend(width, height, out)`: lend this process the
/// kernel's display, `width` × `height` pixels of 32 bits (BGRA in memory,
/// a row right after another), and write to `out` two `u32`: a handle to
/// its memory (contiguous; to be read and pinned for reading through the
/// device's BTI) and one to a virtual interrupt the kernel fires each time
/// it wants what it drew shown. The first call sets the mode; a later one
/// (the next driver, once the previous one is gone) must ask for the same,
/// and is lent the same memory, with a new interrupt.
///
/// `ACCESS_DENIED` to a process that holds no virtio GPU, or not the one
/// the display was first lent to; `ALREADY_BOUND` while a driver holds it
/// (this one too); `INVALID_ARGS` for a mode of no pixels, of more than
/// 8192 on a side, or not the first's, and for an `out` that cannot be
/// written; `BAD_STATE` when the caller's driver was taken back meanwhile;
/// `NO_MEMORY` when the memory cannot be found.
pub const ECLIPSE_DISPLAY_LEND: u32 = super::ECLIPSE_GATEWAY_EXT + 32;

/// The largest side of a lent mode.
const MAX_SIDE: usize = 8192;

/// What the driver is given of the memory: enough to pin it for its
/// device to read (`BTI_PERM_READ` needs `READ` and `MAP`), not to write.
const MEMORY_RIGHTS: Rights =
    Rights::from_bits_truncate(Rights::BASIC.bits() | Rights::READ.bits() | Rights::MAP.bits());

/// The display set aside, at the first driver's mode.
struct Mode {
    width: usize,
    height: usize,
    memory: Arc<VmObject>,
    display: Arc<LentDisplay>,
    /// Whether the kernel's console and software KMS were given it: on the
    /// first lend confirmed, which need not be the first call.
    added: bool,
}

/// Who holds the display. `I` is the owner's interrupt (a type of its own
/// so the rules can be tested without the kernel's objects).
enum Owner<I> {
    Vacant,
    /// Being lent to `proc`, the driver of virtio GPU `device`: its
    /// handles are on their way.
    Pending {
        proc: KoID,
        device: usize,
        ticket: u64,
    },
    /// Lent to `proc` for `device`; the flush fires `irq`.
    Held {
        proc: KoID,
        device: usize,
        /// Read only by the tests' `holds`: the kernel tells lends apart
        /// while they are `Pending`.
        #[cfg_attr(not(test), allow(dead_code))]
        ticket: u64,
        irq: I,
    },
}

/// The display's ownership: see the module.
struct Lease<I> {
    /// The virtio GPU the display is, once one was lent it.
    device: Option<usize>,
    owner: Owner<I>,
    /// What tells a lend from the next: a confirmation that comes after its
    /// driver was taken back must not take its successor's place.
    next_ticket: u64,
}

/// A lend reserved: for which device, and its ticket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Reserved {
    device: usize,
    ticket: u64,
}

impl<I> Lease<I> {
    const fn new() -> Self {
        Self {
            device: None,
            owner: Owner::Vacant,
            next_ticket: 1,
        }
    }

    /// Reserve the display for `proc`, which holds the virtio GPUs `held`.
    fn reserve(&mut self, proc: KoID, held: &[usize]) -> ZxResult<Reserved> {
        let device = match self.device {
            Some(d) if held.contains(&d) => d,
            Some(_) => return Err(ZxError::ACCESS_DENIED),
            None => *held.first().ok_or(ZxError::ACCESS_DENIED)?,
        };
        if !matches!(self.owner, Owner::Vacant) {
            return Err(ZxError::ALREADY_BOUND);
        }
        let ticket = self.next_ticket;
        self.next_ticket += 1;
        self.owner = Owner::Pending {
            proc,
            device,
            ticket,
        };
        Ok(Reserved { device, ticket })
    }

    /// A reserved lend failed: the display is free again, if the
    /// reservation is still this one.
    fn abort(&mut self, r: Reserved) {
        if matches!(self.owner, Owner::Pending { ticket, .. } if ticket == r.ticket) {
            self.owner = Owner::Vacant;
        }
    }

    /// A reserved lend's handles were handed over: it holds the display
    /// from now on, firing `irq`. `Err(irq)` when the reservation is gone
    /// (its driver was taken back meanwhile).
    fn confirm(&mut self, r: Reserved, irq: I) -> Result<(), I> {
        match self.owner {
            Owner::Pending {
                proc,
                device,
                ticket,
            } if ticket == r.ticket => {
                self.owner = Owner::Held {
                    proc,
                    device,
                    ticket,
                    irq,
                };
                self.device = Some(r.device);
                Ok(())
            }
            _ => Err(irq),
        }
    }

    /// `proc` lost virtio GPU `device`. `None` when it held the display
    /// for no such device; otherwise the display is free, and the interrupt
    /// it held, if the lend had been confirmed.
    fn gone(&mut self, proc: KoID, device: usize) -> Option<Option<I>> {
        let owner = match self.owner {
            Owner::Pending {
                proc: p, device: d, ..
            }
            | Owner::Held {
                proc: p, device: d, ..
            } => (p, d),
            Owner::Vacant => return None,
        };
        if owner != (proc, device) {
            return None;
        }
        match core::mem::replace(&mut self.owner, Owner::Vacant) {
            Owner::Held { irq, .. } => Some(Some(irq)),
            _ => Some(None),
        }
    }

    /// Whether the lend `ticket` holds the display.
    #[cfg(test)]
    fn holds(&self, ticket: u64) -> bool {
        matches!(self.owner, Owner::Held { ticket: t, .. } if t == ticket)
    }
}

/// The display lent, once there is one, and who holds it.
struct Lent {
    mode: Option<Mode>,
    lease: Lease<Arc<Interrupt>>,
}

static LENT: Mutex<Lent> = Mutex::new(Lent {
    mode: None,
    lease: Lease::new(),
});

/// Whether `width` × `height` is a mode that can be lent.
fn mode_ok(width: usize, height: usize) -> bool {
    (1..=MAX_SIDE).contains(&width) && (1..=MAX_SIDE).contains(&height)
}

/// The display at `width` × `height`, set aside now if it was not: the
/// first call's mode. `INVALID_ARGS` for another mode.
fn mode_for(mode: &mut Option<Mode>, width: usize, height: usize) -> ZxResult<&Mode> {
    if mode.is_none() {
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
        *mode = Some(Mode {
            width,
            height,
            memory,
            display,
            added: false,
        });
    }
    let m = mode.as_ref().unwrap();
    if (m.width, m.height) != (width, height) {
        return Err(ZxError::INVALID_ARGS);
    }
    Ok(m)
}

pub(super) fn display_lend(proc: &Arc<Process>, args: &[usize; 6]) -> ZxResult {
    let held = super::device_claim::held_indices(proc, kernel_hal::drivers::user::VIRTIO_GPU);
    if held.is_empty() {
        return Err(ZxError::ACCESS_DENIED);
    }
    let (width, height, out) = (args[0], args[1], args[2]);
    if !mode_ok(width, height) {
        return Err(ZxError::INVALID_ARGS);
    }
    // 1. Reserve: nothing the current owner has is touched.
    let (reserved, memory) = {
        let mut lent = LENT.lock();
        let lent = &mut *lent;
        let reserved = lent.lease.reserve(proc.birth(), &held).inspect_err(|e| {
            warn!(
                "display_lend: process {} refused the display: {e:?}",
                proc.id()
            );
        })?;
        match mode_for(&mut lent.mode, width, height) {
            Ok(m) => (reserved, m.memory.clone()),
            Err(e) => {
                lent.lease.abort(reserved);
                return Err(e);
            }
        }
    };
    let abort = |handles: &[u32]| {
        for &h in handles {
            let _ = proc.remove_handle(h);
        }
        LENT.lock().lease.abort(reserved);
    };
    // 2. Hand over, without the lock: writing `out` may fault.
    let irq = Interrupt::new_virtual();
    let mut handles: Vec<u32> = Vec::with_capacity(2);
    for handle in [
        Handle::new(memory, MEMORY_RIGHTS),
        Handle::new(irq.clone(), Rights::DEFAULT_INTERRUPT),
    ] {
        match proc.add_handle(handle) {
            Ok(h) => handles.push(h),
            Err(e) => {
                abort(&handles);
                return Err(e);
            }
        }
    }
    if kernel_hal::user::UserOutPtr::<u32>::from(out)
        .write_array(&handles)
        .is_err()
    {
        abort(&handles);
        return Err(ZxError::INVALID_ARGS);
    }
    // 3. Confirm: only now does the flush fire this driver's interrupt.
    let confirmed = {
        let mut guard = LENT.lock();
        let lent = &mut *guard;
        lent.lease.confirm(reserved, irq.clone()).map(|()| {
            let m = lent.mode.as_mut().expect("a reserved lend has a mode");
            let fire = irq;
            m.display.set_flush(Some(Arc::new(move || {
                let _ = fire.trigger(kernel_hal::timer::timer_now().as_nanos() as i64);
            })));
            (!core::mem::replace(&mut m.added, true)).then(|| m.display.clone())
        })
    };
    let to_add = match confirmed {
        Ok(to_add) => to_add,
        Err(irq) => {
            // Its driver was taken back meanwhile: it is lent nothing.
            for &h in &handles {
                let _ = proc.remove_handle(h);
            }
            let _ = irq.destroy();
            return Err(ZxError::BAD_STATE);
        }
    };
    info!(
        "display_lend: virtio-gpu@{} (process {}) holds the display, {width}x{height}",
        reserved.device,
        proc.id()
    );
    if let Some(display) = to_add {
        // The kernel's console and software KMS find it from now on.
        kernel_hal::drivers::add_lent_display(display);
    }
    Ok(())
}

/// `holder` lost virtio GPU `device` (taken back, before it can be claimed
/// again): if it held the display for it, the flush stops firing its
/// interrupt, the interrupt is destroyed, and the display waits, drawn in
/// still, for the next driver.
pub(super) fn driver_gone(holder: KoID, device: usize) {
    let irq = {
        let mut lent = LENT.lock();
        let lent = &mut *lent;
        let Some(irq) = lent.lease.gone(holder, device) else {
            return;
        };
        if let Some(m) = &lent.mode {
            m.display.set_flush(None);
        }
        irq
    };
    if let Some(irq) = irq {
        let _ = irq.destroy();
    }
    info!("display_lend: virtio-gpu@{device} (process born {holder}) let go of the display");
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use kernel_hal::drivers::scheme::DisplayScheme;

    #[test]
    fn a_mode_has_pixels_and_no_side_past_8192() {
        assert!(mode_ok(1280, 800));
        assert!(mode_ok(8192, 8192));
        assert!(!mode_ok(0, 800));
        assert!(!mode_ok(1280, 0));
        assert!(!mode_ok(8193, 800));
    }

    /// VIRTIO-002 test 1: two drivers at once, one owner.
    #[test]
    fn a_second_reservation_is_refused_while_one_is_on() {
        let mut l: Lease<u32> = Lease::new();
        let a = l.reserve(10, &[0]).unwrap();
        assert_eq!(l.reserve(11, &[0]), Err(ZxError::ALREADY_BOUND));
        // The same process neither.
        assert_eq!(l.reserve(10, &[0]), Err(ZxError::ALREADY_BOUND));
        l.confirm(a, 1).unwrap();
        assert_eq!(l.reserve(11, &[0]), Err(ZxError::ALREADY_BOUND));
    }

    /// VIRTIO-002 test 2: another GPU's driver does not take the display.
    #[test]
    fn the_display_is_the_first_gpus_for_good() {
        let mut l: Lease<u32> = Lease::new();
        let a = l.reserve(10, &[0]).unwrap();
        assert_eq!(a.device, 0);
        l.confirm(a, 1).unwrap();
        assert_eq!(l.reserve(11, &[1]), Err(ZxError::ACCESS_DENIED));
        // Not even once the display is free.
        l.gone(10, 0);
        assert_eq!(l.reserve(11, &[1]), Err(ZxError::ACCESS_DENIED));
        // A process holding both is lent it for the first.
        assert_eq!(l.reserve(12, &[1, 0]).unwrap().device, 0);
    }

    #[test]
    fn nobody_holding_a_gpu_is_refused() {
        let mut l: Lease<u32> = Lease::new();
        assert_eq!(l.reserve(10, &[]), Err(ZxError::ACCESS_DENIED));
    }

    /// VIRTIO-002 tests 3 and 4: the owner gone, its interrupt is handed
    /// back and nothing fires it; the next driver is lent the display.
    #[test]
    fn the_owner_gone_its_interrupt_goes_and_the_next_is_lent_it() {
        let mut l: Lease<u32> = Lease::new();
        let a = l.reserve(10, &[0]).unwrap();
        l.confirm(a, 7).unwrap();
        assert_eq!(l.gone(11, 0), None, "not the owner");
        assert_eq!(l.gone(10, 1), None, "another device of the owner's");
        assert_eq!(l.gone(10, 0), Some(Some(7)));
        assert_eq!(l.gone(10, 0), None, "already gone");
        let b = l.reserve(11, &[0]).unwrap();
        l.confirm(b, 8).unwrap();
        assert!(l.holds(b.ticket));
    }

    /// VIRTIO-002 test 6: a lend that fails half-way leaves no owner and
    /// does not touch the one there was.
    #[test]
    fn an_aborted_lend_leaves_the_display_free() {
        let mut l: Lease<u32> = Lease::new();
        let a = l.reserve(10, &[0]).unwrap();
        l.abort(a);
        let b = l.reserve(11, &[0]).unwrap();
        // A stale abort does not free b's reservation.
        l.abort(a);
        assert_eq!(l.reserve(12, &[0]), Err(ZxError::ALREADY_BOUND));
        l.confirm(b, 1).unwrap();
        assert!(l.holds(b.ticket));
    }

    /// VIRTIO-002 test 6b: the driver taken back while being lent, its
    /// confirmation comes too late and installs nothing.
    #[test]
    fn a_confirmation_after_the_driver_went_is_refused() {
        let mut l: Lease<u32> = Lease::new();
        let a = l.reserve(10, &[0]).unwrap();
        assert_eq!(l.gone(10, 0), Some(None));
        let b = l.reserve(11, &[0]).unwrap();
        assert_eq!(l.confirm(a, 5), Err(5));
        assert!(!l.holds(a.ticket));
        l.confirm(b, 6).unwrap();
        assert!(l.holds(b.ticket));
    }

    /// The device is set only by a lend that went through.
    #[test]
    fn an_aborted_first_lend_does_not_pick_the_device() {
        let mut l: Lease<u32> = Lease::new();
        let a = l.reserve(10, &[1]).unwrap();
        l.abort(a);
        assert_eq!(l.reserve(11, &[0]).unwrap().device, 0);
    }

    fn display(mem: &mut [u8]) -> LentDisplay {
        let info = DisplayInfo {
            width: 4,
            height: 4,
            pitch: 16,
            format: ColorFormat::ARGB8888,
            fb_base_vaddr: mem.as_mut_ptr() as usize,
            fb_size: mem.len(),
        };
        // SAFETY: `mem` outlives the display in each test.
        unsafe { LentDisplay::new(info) }
    }

    /// VIRTIO-002 test 3, on the display: once its owner is gone a flush
    /// tells nobody.
    #[test]
    fn a_flush_after_the_owner_went_tells_nobody() {
        let mut mem = [0u8; 64];
        let d = display(&mut mem);
        let told = Arc::new(AtomicUsize::new(0));
        let t = told.clone();
        d.set_flush(Some(Arc::new(move || {
            t.fetch_add(1, Ordering::Relaxed);
        })));
        d.flush().unwrap();
        // What `driver_gone` does.
        d.set_flush(None);
        d.flush().unwrap();
        assert_eq!(told.load(Ordering::Relaxed), 1);
    }

    /// VIRTIO-002 test 5: a mode not the first's is refused and the first
    /// stays.
    #[test]
    fn another_mode_is_refused_and_the_first_stays() {
        let mut mem = [0u8; 64];
        let mut mode = Some(Mode {
            width: 4,
            height: 4,
            memory: VmObject::new_paged(1),
            display: Arc::new(display(&mut mem)),
            added: true,
        });
        assert_eq!(mode_for(&mut mode, 8, 4).err(), Some(ZxError::INVALID_ARGS));
        let m = mode.as_ref().unwrap();
        assert_eq!((m.width, m.height), (4, 4));
        assert!(mode_for(&mut mode, 4, 4).is_ok());
    }

    #[test]
    fn the_memory_is_lent_to_be_read_not_written() {
        assert!(MEMORY_RIGHTS.contains(Rights::READ | Rights::MAP));
        assert!(!MEMORY_RIGHTS.contains(Rights::WRITE));
    }
}
