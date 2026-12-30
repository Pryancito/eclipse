//! x86 I/O port permissions of user threads: `ioperm(2)` and `iopl(2)`.
//!
//! A thread's rights are an [`IoBitmap`] (one bit per port, 1 = denied, as
//! the hardware reads it) and, for `iopl(3)`, "every port". They live with the
//! thread; each CPU's TSS has room for one bitmap, filled lazily on the way to
//! ring 3 and switched off for every trip nobody [`arm`]ed. That is Linux's
//! model since 5.5, `iopl(3)` included: it is emulated with an all-zero
//! bitmap, never by raising `RFLAGS.IOPL`, so `cli`/`sti` keep faulting.
//!
//! Only x86_64 bare metal has the hardware; elsewhere [`SUPPORTED`] is false
//! and [`arm`] does nothing.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};

/// Ports there are: the bitmap's bits (Linux's `IO_BITMAP_BITS`).
pub const IO_BITMAP_BITS: usize = 65536;
/// Bytes of a full bitmap.
pub const IO_BITMAP_BYTES: usize = IO_BITMAP_BITS / 8;

/// Whether this kernel can grant ports at all.
pub const SUPPORTED: bool = cfg!(all(target_arch = "x86_64", not(feature = "libos")));

/// What a thread's rights look like to the CPU: 0 none, 1 every port
/// (`iopl(3)`), anything else the sequence number of one [`IoBitmap`].
pub const SEQ_NONE: u64 = 0;
/// See [`SEQ_NONE`].
pub const SEQ_ALL: u64 = 1;

/// Sequence numbers for bitmaps: new for every change, so that a CPU that
/// remembers the number of what it copied knows whether it still holds it.
static NEXT_SEQ: AtomicU64 = AtomicU64::new(SEQ_ALL + 1);

fn next_seq() -> u64 {
    NEXT_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// One thread's `ioperm(2)` bitmap.
///
/// Shared between a thread and the children it made until one of them
/// changes it (Linux's refcounted `io_bitmap`, copied on write): see
/// [`IoBitmap::set_range`].
#[derive(Clone)]
pub struct IoBitmap {
    seq: u64,
    /// Bytes up to and including the last one with a granted port.
    max: usize,
    bits: [u8; IO_BITMAP_BYTES],
}

impl core::fmt::Debug for IoBitmap {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("IoBitmap")
            .field("seq", &self.seq)
            .field("max", &self.max)
            .finish()
    }
}

/// Why a change of the bitmap failed: there was no memory for it.
#[derive(Debug, PartialEq, Eq)]
pub struct NoMemory;

impl IoBitmap {
    /// The sequence number the CPU knows this bitmap by.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// The leading bytes that may grant a port; the rest deny all.
    pub fn bytes(&self) -> &[u8] {
        &self.bits[..self.max]
    }

    /// Whether `port` is granted.
    pub fn allows(&self, port: u16) -> bool {
        self.bits[port as usize / 8] & (1 << (port % 8)) == 0
    }

    /// Grant (`allow`) or take away ports `from..from + num` in `map`,
    /// creating it when there is none and dropping it when nothing is left
    /// granted. Ranges are the caller's to check (`from + num` within
    /// [`IO_BITMAP_BITS`]). A bitmap shared with another thread is copied
    /// first, so the change is this thread's only.
    pub fn set_range(
        map: &mut Option<Arc<IoBitmap>>,
        from: usize,
        num: usize,
        allow: bool,
    ) -> Result<(), NoMemory> {
        debug_assert!(from + num <= IO_BITMAP_BITS);
        if map.is_none() {
            if !allow {
                return Ok(());
            }
            *map = Some(
                Arc::try_new(IoBitmap {
                    seq: 0,
                    max: 0,
                    bits: [!0; IO_BITMAP_BYTES],
                })
                .map_err(|_| NoMemory)?,
            );
        }
        let arc = map.as_mut().unwrap();
        if Arc::get_mut(arc).is_none() {
            *arc = Arc::try_new((**arc).clone()).map_err(|_| NoMemory)?;
        }
        let b = Arc::get_mut(arc).unwrap();
        for port in from..from + num {
            let (byte, bit) = (port / 8, 1u8 << (port % 8));
            if allow {
                b.bits[byte] &= !bit;
            } else {
                b.bits[byte] |= bit;
            }
        }
        b.max = b.bits.iter().rposition(|&x| x != !0).map_or(0, |i| i + 1);
        b.seq = next_seq();
        if b.max == 0 {
            *map = None;
        }
        Ok(())
    }
}

/// Before `enter_uspace`, on the CPU the trip goes out from: give this one
/// trip the rights `seq` stands for. `bitmap` is asked for only when this
/// CPU's TSS does not hold them already; it returns the thread's bitmap.
///
/// Nothing is needed for a thread with no rights ([`SEQ_NONE`]): a trip
/// nobody armed goes out with every port denied.
#[inline]
pub fn arm(seq: u64, bitmap: impl FnOnce() -> Option<Arc<IoBitmap>>) {
    if seq == SEQ_NONE {
        return;
    }
    #[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
    {
        if trapframe::ioport::arm_cached(seq) {
            return;
        }
        if seq == SEQ_ALL {
            trapframe::ioport::arm_load(None);
            return;
        }
        // The bitmap may have changed since `seq` was read (only by the
        // thread itself, which is here): what is loaded is what it is now.
        match bitmap() {
            Some(map) => trapframe::ioport::arm_load(Some(trapframe::ioport::Bitmap {
                seq: map.seq(),
                bytes: map.bytes(),
            })),
            None => trapframe::ioport::disarm(),
        }
    }
    #[cfg(not(all(target_arch = "x86_64", not(feature = "libos"))))]
    let _ = bitmap;
}

/// Take back an [`arm`] whose trip out is not made after all.
#[inline]
pub fn disarm() {
    #[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
    trapframe::ioport::disarm();
}

/// Whether ring 3 on this CPU can reach `port` right now. Diagnostics.
pub fn port_allowed_here(port: u16) -> bool {
    #[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
    {
        trapframe::ioport::port_allowed(port)
    }
    #[cfg(not(all(target_arch = "x86_64", not(feature = "libos"))))]
    {
        let _ = port;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_grant_makes_a_bitmap_and_taking_it_all_back_drops_it() {
        let mut map = None;
        IoBitmap::set_range(&mut map, 0x80, 1, false).unwrap();
        assert!(map.is_none(), "taking away from nothing makes nothing");
        IoBitmap::set_range(&mut map, 0x80, 2, true).unwrap();
        let b = map.as_ref().unwrap();
        assert!(b.allows(0x80) && b.allows(0x81) && !b.allows(0x82) && !b.allows(0x7f));
        assert_eq!(b.bytes().len(), 0x80 / 8 + 1);
        IoBitmap::set_range(&mut map, 0x80, 1, false).unwrap();
        assert!(map.as_ref().unwrap().allows(0x81));
        IoBitmap::set_range(&mut map, 0x81, 1, false).unwrap();
        assert!(map.is_none());
    }

    #[test]
    fn every_change_has_a_new_sequence_number() {
        let mut map = None;
        IoBitmap::set_range(&mut map, 1, 1, true).unwrap();
        let s1 = map.as_ref().unwrap().seq();
        IoBitmap::set_range(&mut map, 2, 1, true).unwrap();
        let s2 = map.as_ref().unwrap().seq();
        assert!(s1 > SEQ_ALL && s2 > SEQ_ALL && s1 != s2);
    }

    /// `ioperm.c` (kselftest): a forked child that drops a port keeps it
    /// for the parent.
    #[test]
    fn a_shared_bitmap_is_copied_before_a_change() {
        let mut parent = None;
        IoBitmap::set_range(&mut parent, 0x80, 1, true).unwrap();
        let mut child = parent.clone();
        IoBitmap::set_range(&mut child, 0x81, 1, true).unwrap();
        IoBitmap::set_range(&mut child, 0x80, 1, false).unwrap();
        let (p, c) = (parent.unwrap(), child.unwrap());
        assert!(p.allows(0x80) && !p.allows(0x81));
        assert!(!c.allows(0x80) && c.allows(0x81));
        assert_ne!(p.seq(), c.seq());
    }

    #[test]
    fn the_last_port_is_reachable() {
        let mut map = None;
        IoBitmap::set_range(&mut map, IO_BITMAP_BITS - 3, 3, true).unwrap();
        let b = map.unwrap();
        assert!(b.allows(0xffff) && b.allows(0xfffd) && !b.allows(0xfffc));
        assert_eq!(b.bytes().len(), IO_BITMAP_BYTES);
    }
}
