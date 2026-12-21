//! Taking a controller that the firmware left running, and resetting it
//! so that nothing of its is still in force (xHCI 1.2 §4.2, §5.4.1).
//!
//! This is the only part of the driver whose work is different on the
//! FIRST start after the machine is switched on. A controller the driver
//! restarts has been halted and reset by the kernel half a second
//! earlier, so its reset finishes in microseconds; the one it finds at
//! boot is live, configured by the firmware, and in the middle of the
//! handoff.
//!
//! Two things the first start has to do and a restart does not:
//!
//! - **Wait for CNR before writing anything.** While USBSTS.CNR (bit 11)
//!   reads one the controller "may not respond to any register access",
//!   and a write to an operational register can simply be DISCARDED
//!   (§5.4.2). Writing HCRST there means the reset never happens: the
//!   controller keeps the firmware's slot contexts, its device context
//!   base and its port state while the driver writes its own rings on
//!   top, and everything on that controller half works until somebody
//!   restarts the driver. The kernel's own xHCI driver waits for CNR
//!   both before and after its reset; this one did not wait at all.
//! - **Make sure the reset took.** HCRST returns every operational
//!   register to its default (§5.4.1), so a controller that still
//!   carries a slot count or a device context base after it did not
//!   reset, whatever USBCMD says. That is worth asking rather than
//!   assuming, because the answer decides whether the next thing the
//!   driver writes lands on a clean controller or on the firmware's.

use super::{wait, Regs, CMD_INTE, CMD_RESET, CMD_RUN};
use super::{CONFIG, DCBAAP, STS_CNR, STS_HALTED, USBCMD, USBSTS};

/// How many times the reset is asked for before the driver goes on with
/// a controller that would not take it, saying so.
pub const RESET_TRIES: u8 = 3;

/// Whether a reset left the controller in its default state: no slots
/// enabled, no device context base, and halted. A controller that still
/// carries any of those kept the firmware's state and did NOT reset.
///
/// `config` is CONFIG, `dcbaap_lo` the low half of DCBAAP, and `usbsts`
/// USBSTS, all read after the reset.
pub fn reset_left_defaults(config: u32, dcbaap_lo: u32, usbsts: u32) -> bool {
    config & 0xff == 0 && dcbaap_lo & !0x3f == 0 && usbsts & STS_HALTED != 0
}

/// Halt the controller and reset it, with the waits the spec asks for on
/// either side, and say whether the reset took.
///
/// # Safety
/// `regs` is the claimed BAR, mapped, and `op` the offset of its
/// operational registers.
pub(super) unsafe fn halt_and_reset(regs: &Regs, op: usize) -> Result<(), String> {
    // Before ANY write: a controller that is not ready can discard it.
    wait("was ready to be written to", || {
        regs.r32(op + USBSTS) & STS_CNR == 0
    })?;
    regs.w32(op + USBCMD, regs.r32(op + USBCMD) & !(CMD_RUN | CMD_INTE));
    wait("halted", || regs.r32(op + USBSTS) & STS_HALTED != 0)?;
    for left in (0..RESET_TRIES).rev() {
        regs.w32(op + USBCMD, regs.r32(op + USBCMD) | CMD_RESET);
        wait("came out of reset", || {
            regs.r32(op + USBCMD) & CMD_RESET == 0
        })?;
        // The reset itself makes the controller not ready for a while.
        wait("was ready after its reset", || {
            regs.r32(op + USBSTS) & STS_CNR == 0
        })?;
        if reset_left_defaults(
            regs.r32(op + CONFIG),
            regs.r32(op + DCBAAP),
            regs.r32(op + USBSTS),
        ) {
            return Ok(());
        }
        println!(
            "udrv-xhci: the reset did not take (CONFIG {:#x}, DCBAAP {:#x}, USBSTS {:#x}){}",
            regs.r32(op + CONFIG),
            regs.r32(op + DCBAAP),
            regs.r32(op + USBSTS),
            if left > 0 { ": asking again" } else { "" }
        );
    }
    // Going on is what it did before this was looked at, and a driver
    // that dies here is one init restarts for ever.
    println!(
        "udrv-xhci: going on with a controller that kept the firmware's state: \
         its devices may half work until this driver is restarted"
    );
    Ok(())
}
