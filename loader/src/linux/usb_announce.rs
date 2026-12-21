//! [`ECLIPSE_USB_ANNOUNCE`]: the USB devices a userspace driver found, given
//! to the kernel so that `/sys/bus/usb/devices` -- and so `lsusb` -- has
//! something to list.
//!
//! By default the xHCI of this system is driven from userspace
//! (`tools/eclipse-udrivers`, `udrv-xhci`), and the kernel's USB stack is
//! not even registered. Everything that reads `/sys/bus/usb` therefore saw an
//! empty machine: `lsusb` answered "No such file or directory" on a box with
//! five host controllers and a keyboard, a mouse and a stick on them. The
//! driver knows all of it -- it read every descriptor itself to enumerate
//! the device -- and this is how it says so.
//!
//! It is the same favour [`ECLIPSE_BLOCK_SERVE`](super::ECLIPSE_BLOCK_SERVE)
//! does for a disk's maker and model: a short piece of text from a trusted
//! process, parsed strictly, published read-only. The driver re-announces its
//! whole list whenever the list changes, so a hot-plug is one call and the
//! call is idempotent; the bus goes away on its own when the process does
//! (`linux_object::fs::sysfs::usb`).
//!
//! What this trusts: that the driver tells the truth about its own bus. What
//! it does not: the bus number, which the kernel hands out per controller --
//! five `udrv-xhci` each counting from one would have put two keyboards at
//! `1-2`.

use alloc::sync::Arc;
use linux_object::fs::sysfs_usb as usb;
use zircon_object::task::Process;
use zircon_object::{ZxError, ZxResult};

/// `eclipse_usb_announce(text, len) -> busnum`: `text` is the controller's
/// PCI address on its first line and one device per line after it, tab
/// separated (see [`usb::parse`]); `len` is how many bytes of it there are.
/// Answers the bus's number, which is the `BUSNUM` of every device on it and
/// stays the same for as long as that controller keeps announcing.
///
/// Replaces whatever that controller said before. A text of nothing but the
/// address is a controller with nothing plugged into it, which still has a
/// bus and a root hub -- that is how `lsusb` shows that a controller was
/// found at all.
pub const ECLIPSE_USB_ANNOUNCE: u32 = super::ECLIPSE_GATEWAY_EXT + 33;

/// The longest announcement, in bytes. A device's line is a few hundred at
/// most (three string descriptors of [`usb::STRING_MAX`]), and there are at
/// most [`usb::MAX_DEVICES`] of them.
pub const TEXT_MAX: usize = 128 * 1024;

/// [`ECLIPSE_USB_ANNOUNCE`]: `args[0]` the text, `args[1]` its length.
pub fn usb_announce(proc: &Arc<Process>, args: &[usize; 6]) -> ZxResult<u32> {
    let text = read_text(args[0], args[1])?;
    let announcement = usb::parse(&text).ok_or(ZxError::INVALID_ARGS)?;
    Ok(usb::announce(
        &announcement.controller,
        Some(Arc::downgrade(proc)),
        announcement.devices,
    ))
}

/// What the driver wrote, copied in.
///
/// Read with [`UserInPtr`](kernel_hal::user::UserInPtr) and never
/// dereferenced: a bare deref of an address a process has not mapped takes
/// the machine down here, where userspace only meant to pass a bad pointer.
fn read_text(at: usize, len: usize) -> ZxResult<alloc::string::String> {
    if at == 0 || len == 0 || len > TEXT_MAX {
        return Err(ZxError::INVALID_ARGS);
    }
    let raw = kernel_hal::user::UserInPtr::<u8>::from(at)
        .read_array(len)
        .map_err(|_| ZxError::INVALID_ARGS)?;
    alloc::string::String::from_utf8(raw).map_err(|_| ZxError::INVALID_ARGS)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The number is the one the gateway table in `zx.rs` of the drivers
    /// crate spells, and no other call's.
    #[test]
    fn the_call_number_is_the_one_the_drivers_use() {
        assert_eq!(ECLIPSE_USB_ANNOUNCE, 0x4021);
    }

    #[test]
    fn a_text_that_cannot_be_read_is_invalid_args_and_not_a_dead_machine() {
        // A null pointer, nothing at all, and more than the cap: none of
        // these reaches `UserInPtr`.
        assert_eq!(read_text(0, 10).unwrap_err(), ZxError::INVALID_ARGS);
        assert_eq!(read_text(0x1000, 0).unwrap_err(), ZxError::INVALID_ARGS);
        assert_eq!(
            read_text(0x1000, TEXT_MAX + 1).unwrap_err(),
            ZxError::INVALID_ARGS
        );
    }
}
