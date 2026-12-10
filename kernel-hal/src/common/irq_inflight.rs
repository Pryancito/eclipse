//! Which interrupt each CPU took last, and whether its dispatch got as far
//! as the end of interrupt.
//!
//! An x86 Local APIC accepts nothing of a vector's priority class or below
//! while that vector is in service, until its end of interrupt (EOI) is
//! written. One taken interrupt whose dispatch never reaches the EOI
//! therefore leaves that CPU deaf for good: in QEMU it was CPU 0 with the
//! timer vector (0xf1) in service, so every device MSI -- all aimed at
//! CPU 0 -- waited in its IRR forever, and the served AHCI disk, then the
//! file system on it, were killed as hung, again and again.
//!
//! The idle path ([`check_before_halt`]) is a place where no interrupt can
//! be in service: it runs between tasks. Finding one there, it says which
//! vector, how the last interrupt of this CPU came in and whether its
//! dispatch finished, and where the idle path was called from; then it
//! writes the missing EOI, so the CPU hears its devices again.

use crate::config::MAX_CORE_NUM;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Per CPU, the last [`RING`] interrupts taken: `vector | from_user << 8 |
/// dispatched << 9 | done << 10`, and the RIP each interrupted.
const RING: usize = 8;
static TAKEN: [[AtomicU64; RING]; MAX_CORE_NUM] =
    [const { [const { AtomicU64::new(0) }; RING] }; MAX_CORE_NUM];
static TAKEN_RIP: [[AtomicU64; RING]; MAX_CORE_NUM] =
    [const { [const { AtomicU64::new(0) }; RING] }; MAX_CORE_NUM];
/// Per CPU: interrupts taken (the ring's next slot is this modulo RING).
static ENTERED: [AtomicU64; MAX_CORE_NUM] = [const { AtomicU64::new(0) }; MAX_CORE_NUM];
/// Repairs made, all CPUs.
static REPAIRS: AtomicU64 = AtomicU64::new(0);
/// Dispatches that ran on a CPU other than the one that took them.
static MOVED: AtomicU64 = AtomicU64::new(0);

const DISPATCHED: u64 = 1 << 9;
const DONE: u64 = 1 << 10;

fn cpu() -> Option<usize> {
    let c = crate::cpu::cpu_id() as usize;
    (c < MAX_CORE_NUM).then_some(c)
}

/// An interrupt was taken: `from_user` when it came in user mode, at `rip`.
#[inline]
pub fn note_taken(vector: usize, from_user: bool, rip: u64) {
    if let Some(c) = cpu() {
        let i = ENTERED[c].fetch_add(1, Relaxed) as usize % RING;
        TAKEN[c][i].store(vector as u64 & 0xff | (from_user as u64) << 8, Relaxed);
        TAKEN_RIP[c][i].store(rip, Relaxed);
    }
}

/// The newest ring entry of this CPU still waiting for `bit`, for `vector`.
fn mark(vector: usize, bit: u64) -> bool {
    let Some(c) = cpu() else { return true };
    let n = ENTERED[c].load(Relaxed) as usize;
    for back in 1..=RING.min(n) {
        let slot = &TAKEN[c][(n - back) % RING];
        let v = slot.load(Relaxed);
        if v & 0xff == vector as u64 & 0xff && v & bit == 0 {
            slot.store(v | bit, Relaxed);
            return true;
        }
    }
    false
}

/// `vector` is being dispatched (its EOI, early or late, is up to the
/// controller from here). Says so when this CPU never took it: the
/// dispatch moved CPUs, and its EOI goes to the wrong Local APIC.
#[inline]
pub fn note_dispatched(vector: usize) {
    if !mark(vector, DISPATCHED) {
        let n = MOVED.fetch_add(1, Relaxed);
        if n < 8 {
            warn!(
                "[irq-stuck] cpu {} dispatches vector {:#x} it did not take: the dispatch moved CPUs",
                cpu().unwrap_or(0),
                vector
            );
        }
    }
}

/// `vector`'s dispatch returned: its late EOI, if any, is written.
#[inline]
pub fn note_done(vector: usize) {
    if !mark(vector, DONE) {
        let n = MOVED.fetch_add(1, Relaxed);
        if n < 8 {
            warn!(
                "[irq-stuck] cpu {} returns from vector {:#x} it did not take: the handler moved CPUs, its late EOI went to the wrong one",
                cpu().unwrap_or(0),
                vector
            );
        }
    }
}

/// Repairs made since boot (an EOI the idle path had to write).
pub fn repairs() -> u64 {
    REPAIRS.load(Relaxed)
}

/// Before a halt: an interrupt still in service here is one whose EOI was
/// never written. Report it (the first few times) and write it.
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
pub fn check_before_halt() {
    use zcore_drivers::irq::x86::Apic;
    let Some(vector) = Apic::highest_in_service() else {
        return;
    };
    let n = REPAIRS.fetch_add(1, Relaxed);
    if n < 8 {
        let name = |a: u64| match crate::ksyms::lookup(a) {
            Some((f, off)) => alloc::format!("{f}+{off:#x}"),
            None => alloc::format!("{a:#x}"),
        };
        let c = cpu().unwrap_or(0);
        warn!(
            "[irq-stuck] cpu {} halts with vector {:#x} in service (no EOI), ISR words {:08x?}; its last interrupts, newest first:",
            c, vector, Apic::isr_words()
        );
        let n = ENTERED[c].load(Relaxed) as usize;
        for back in 1..=RING.min(n) {
            let i = (n - back) % RING;
            let v = TAKEN[c][i].load(Relaxed);
            warn!(
                "[irq-stuck]   {:#x} from {} at {}{}{}",
                v & 0xff,
                if v >> 8 & 1 != 0 { "user" } else { "kernel" },
                name(TAKEN_RIP[c][i].load(Relaxed)),
                if v & DISPATCHED != 0 {
                    ", dispatched"
                } else {
                    ", NEVER dispatched here"
                },
                if v & DONE != 0 {
                    ", returned"
                } else {
                    ", NOT returned"
                },
            );
        }
        // Where the idle path was called from: inside a handler, or at
        // task level with a stale vector.
        let mut rbp: u64;
        unsafe { core::arch::asm!("mov {}, rbp", out(reg) rbp, options(nomem, nostack)) };
        for depth in 0..12 {
            if rbp < 0xffff_8000_0000_0000 || !rbp.is_multiple_of(8) {
                break;
            }
            let ret = unsafe { core::ptr::read_volatile((rbp + 8) as *const u64) };
            if !crate::kaddr::is_kernel_text(ret) {
                break;
            }
            warn!("[irq-stuck]   #{} {}", depth, name(ret));
            let next = unsafe { core::ptr::read_volatile(rbp as *const u64) };
            if next <= rbp {
                break;
            }
            rbp = next;
        }
    }
    // Up to one EOI per vector that can be in service.
    for _ in 0..16 {
        Apic::eoi_raw();
        if Apic::highest_in_service().is_none() {
            break;
        }
    }
}

/// No Local APIC to ask off bare x86_64.
#[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
pub fn check_before_halt() {}

#[cfg(test)]
mod tests {
    //! The ring the idle path reads when it finds a vector left in service.
    //! On the host each test thread has a CPU slot of its own, so each test
    //! has its own ring; only `MOVED` is shared, and is read as a delta.
    use super::*;

    /// This thread's ring, newest first: `(vector, from_user, dispatched,
    /// done, rip)`.
    fn ring() -> std::vec::Vec<(u64, bool, bool, bool, u64)> {
        let c = cpu().unwrap();
        let n = ENTERED[c].load(Relaxed) as usize;
        (1..=RING.min(n))
            .map(|back| {
                let i = (n - back) % RING;
                let v = TAKEN[c][i].load(Relaxed);
                (
                    v & 0xff,
                    v >> 8 & 1 != 0,
                    v & DISPATCHED != 0,
                    v & DONE != 0,
                    TAKEN_RIP[c][i].load(Relaxed),
                )
            })
            .collect()
    }

    #[test]
    fn an_interrupt_is_recorded_then_marked_dispatched_and_returned() {
        note_taken(0x3a, true, 0x4000);
        assert_eq!(ring()[0], (0x3a, true, false, false, 0x4000));
        note_dispatched(0x3a);
        assert_eq!(ring()[0], (0x3a, true, true, false, 0x4000));
        note_done(0x3a);
        assert_eq!(ring()[0], (0x3a, true, true, true, 0x4000));
        // Only the low byte is the vector.
        note_taken(0x1f1, false, 0xffff_8000_0000_1000);
        assert_eq!(ring()[0].0, 0xf1);
        assert!(!ring()[0].1);
    }

    #[test]
    fn a_nested_interrupt_marks_the_newest_entry_of_its_vector() {
        // The timer interrupts a disk interrupt's handler, then a second
        // disk interrupt comes in under the first one's dispatch.
        note_taken(0x3a, false, 1);
        note_taken(0xf1, false, 2);
        note_taken(0x3a, false, 3);
        note_dispatched(0x3a);
        let r = ring();
        assert_eq!(
            (r[0].4, r[0].2),
            (3, true),
            "the newest 0x3a is the one dispatched"
        );
        assert_eq!((r[2].4, r[2].2), (1, false));
        // The next dispatch of 0x3a finds the older one.
        note_dispatched(0x3a);
        assert!(ring()[2].2);
        // The timer's own return is its own.
        note_dispatched(0xf1);
        note_done(0xf1);
        let r = ring();
        assert!(r[1].2 && r[1].3);
        assert!(!r[0].3 && !r[2].3, "the disk dispatches have not returned");
    }

    #[test]
    fn a_dispatch_of_a_vector_this_cpu_did_not_take_is_counted_as_moved() {
        let moved = MOVED.load(Relaxed);
        note_dispatched(0x77);
        note_done(0x77);
        assert_eq!(MOVED.load(Relaxed), moved + 2);
        // Already dispatched once: a second dispatch of the same entry is a
        // move too, never a second mark.
        note_taken(0x78, false, 9);
        note_dispatched(0x78);
        let before = MOVED.load(Relaxed);
        note_dispatched(0x78);
        assert_eq!(MOVED.load(Relaxed), before + 1);
    }

    #[test]
    fn the_ring_keeps_the_last_eight_and_an_old_entry_is_gone() {
        note_taken(0x40, false, 100);
        for i in 0..RING as u64 {
            note_taken(0x50, false, 200 + i);
        }
        let r = ring();
        assert_eq!(r.len(), RING);
        assert!(r.iter().all(|e| e.0 == 0x50), "0x40 was written over");
        assert_eq!(r[0].4, 200 + RING as u64 - 1);
        let moved = MOVED.load(Relaxed);
        note_dispatched(0x40);
        assert_eq!(MOVED.load(Relaxed), moved + 1, "too old to be found");
    }

    #[test]
    fn off_bare_x86_64_there_is_nothing_to_repair() {
        let before = repairs();
        check_before_halt();
        assert_eq!(repairs(), before);
    }
}
