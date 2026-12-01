//! The PC's PCI configuration mechanism #1, 0xCF8/0xCFC, behind the one
//! lock every user of it in the kernel takes.
//!
//! An access is two port operations: the function and register into
//! CONFIG_ADDRESS (0xCF8), then the dword through CONFIG_DATA (0xCFC). The
//! ports are the machine's, not a function's, so an address written by one
//! CPU between another's address and data sends that data to (or reads it
//! from) whichever function the first one named: a hot-plug poll's Slot
//! Status clear lands in a GPU's command register, a VT-d scope walk reads a
//! bridge number out of an NVMe controller. Every pair in the kernel goes
//! through [`read32`] or [`write32`] (the bus scan, the drivers and the
//! hot-plug poller through `PortOpsImpl`, the IOMMU's scope walk in
//! `kernel_hal`, Zircon's `zx_pci_cfg_pio_rw` in `zircon_object`), or holds
//! [`locked`] for a read-modify-write.
//!
//! The lock is a kernel spinlock, interrupts off while it is held: an
//! interrupt taken between the two halves on the same CPU must not be able
//! to start a pair of its own. ECAM (memory-mapped configuration) needs
//! none of this: each access is one load or store at its own address.

use x86_64::instructions::port::Port;

/// CONFIG_ADDRESS and CONFIG_DATA.
pub const CONFIG_ADDRESS: u16 = 0xCF8;
pub const CONFIG_DATA: u16 = 0xCFC;

static LOCK: lock::Mutex<()> = lock::Mutex::new(());

/// Run `f` with the configuration ports to itself. `f` must not take the
/// lock again (through [`read32`], [`write32`] or a `PortOpsImpl` access):
/// it is not reentrant.
pub fn locked<R>(f: impl FnOnce() -> R) -> R {
    let _one = LOCK.lock();
    f()
}

/// The dword `address` names (enable bit, bus, device, function, register),
/// read through the ports. Call with the lock held ([`locked`]).
///
/// # Safety
/// Port I/O: ring 0 on a machine with the mechanism.
pub unsafe fn read32_unlocked(address: u32) -> u32 {
    unsafe {
        Port::<u32>::new(CONFIG_ADDRESS).write(address);
        Port::<u32>::new(CONFIG_DATA).read()
    }
}

/// Write `val` to the dword `address` names. Call with the lock held.
///
/// # Safety
/// As [`read32_unlocked`].
pub unsafe fn write32_unlocked(address: u32, val: u32) {
    unsafe {
        Port::<u32>::new(CONFIG_ADDRESS).write(address);
        Port::<u32>::new(CONFIG_DATA).write(val);
    }
}

/// [`read32_unlocked`] under the lock.
///
/// # Safety
/// As [`read32_unlocked`].
pub unsafe fn read32(address: u32) -> u32 {
    locked(|| unsafe { read32_unlocked(address) })
}

/// [`write32_unlocked`] under the lock.
///
/// # Safety
/// As [`read32_unlocked`].
pub unsafe fn write32(address: u32, val: u32) {
    locked(|| unsafe { write32_unlocked(address, val) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lock_is_free_again_after_each_use_and_returns_what_f_did() {
        assert_eq!(locked(|| 7), 7);
        // Not left held: a second take does not spin forever.
        assert!(locked(|| LOCK.try_lock().is_none()));
        assert!(LOCK.try_lock().is_some());
    }
}
