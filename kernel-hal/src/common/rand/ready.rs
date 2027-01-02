//! Random bytes made ahead of time, for the small requests.
//!
//! A request of its own costs four SHA-512 and three AES-256 key schedules,
//! however few bytes it is for, and nearly every request is for a few: the
//! sixteen of a new program's canary, the eight of a hash table's seed. So
//! each CPU keeps [`READY`] bytes of one request and hands them out.
//!
//! What a request of its own gave is kept:
//!
//! * A byte is wiped as it is handed out, here and on the stack, so nothing read from here later
//!   says what it was.
//! * No byte is handed out twice: taking and wiping are one step under a
//!   lock.
//! * Nobody waits. Whoever finds the lock taken, an interrupt that arrived
//!   in the middle of a request among them, makes a request of its own.
//! * What is written to `/dev/random` is in the very next byte: bytes made
//!   before the write ([`Crng::epoch`]) are thrown away.
//!
//! What changes is that the clock and the hardware word are mixed in once
//! for every [`READY`] bytes, not once for every request.

use lock::Mutex;
use zeroize::Zeroize;

use super::Crng;
use crate::config::MAX_CORE_NUM;

/// How many bytes a CPU keeps.
pub const READY: usize = 512;
/// The longest request served from them: past it, one of its own is as good.
pub const SMALL: usize = 64;

/// One CPU's bytes: `bytes[used..]` have not been handed out.
struct Slot {
    bytes: [u8; READY],
    used: usize,
    epoch: u64,
}

/// Every CPU's bytes.
pub struct Ready([Mutex<Slot>; MAX_CORE_NUM]);

impl Ready {
    pub const fn new() -> Self {
        Ready(
            [const {
                Mutex::new(Slot {
                    bytes: [0; READY],
                    used: READY,
                    epoch: 0,
                })
            }; MAX_CORE_NUM],
        )
    }

    /// Fills `buf`, of at most [`SMALL`] bytes, from what `cpu` keeps. When
    /// there is not enough, `stir` mixes something new into `g` and `g`
    /// makes more. `cpu` says only where to look: any number is safe.
    pub fn fill(&self, cpu: usize, g: &Crng, buf: &mut [u8], stir: impl FnOnce(&Crng)) {
        let n = buf.len();
        debug_assert!(n <= SMALL);
        let slot = &self.0[cpu % MAX_CORE_NUM];
        let epoch = g.epoch();
        // Through the stack: `buf` may be memory that faults when written,
        // which must not happen with the lock held.
        let mut out = [0u8; SMALL];
        let served = slot.try_lock().is_some_and(|mut s| {
            let had = s.epoch == epoch && READY - s.used >= n;
            if had {
                let from = s.used;
                s.used += n;
                let taken = &mut s.bytes[from..from + n];
                out[..n].copy_from_slice(taken);
                taken.zeroize();
            }
            had
        });
        if !served {
            stir(g);
            // Made with the lock free: it takes long, and the lock keeps
            // interrupts out.
            let mut fresh = [0u8; READY];
            g.fill(&mut fresh);
            out[..n].copy_from_slice(&fresh[..n]);
            fresh[..n].zeroize();
            if let Some(mut s) = slot.try_lock() {
                s.bytes.copy_from_slice(&fresh);
                s.used = n;
                // As read before they were made: a write in between leaves
                // them out of date.
                s.epoch = epoch;
            }
            fresh.zeroize();
        }
        buf.copy_from_slice(&out[..n]);
        out[..n].zeroize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{collections::BTreeSet, sync::Arc, vec::Vec};
    use core::sync::atomic::Ordering;

    fn seeded() -> Crng {
        let g = Crng::new();
        g.absorb(b"seed");
        g
    }

    fn made(g: &Crng) -> u64 {
        g.requests.load(Ordering::Relaxed)
    }

    #[test]
    fn small_requests_share_the_work_of_one() {
        let (g, r) = (seeded(), Ready::new());
        let mut seen = BTreeSet::new();
        for _ in 0..READY / 16 {
            let mut b = [0u8; 16];
            r.fill(0, &g, &mut b, |_| {});
            assert!(seen.insert(b), "the same bytes came out twice");
        }
        assert_eq!(made(&g), 1, "a small request paid for one of its own");
        r.fill(0, &g, &mut [0; 16], |_| {});
        assert_eq!(made(&g), 2, "bytes came out of an empty slot");
    }

    #[test]
    fn what_was_handed_out_is_wiped_and_the_rest_is_not() {
        let (g, r) = (seeded(), Ready::new());
        for n in [16usize, 64, 7] {
            r.fill(3, &g, &mut [0; SMALL][..n], |_| {});
        }
        let s = r.0[3].lock();
        assert_eq!(s.used, 87);
        assert!(s.bytes[..87].iter().all(|b| *b == 0));
        assert!(s.bytes[87..].chunks(16).all(|c| c != &[0; 16][..c.len()]));
    }

    #[test]
    fn a_taken_slot_is_not_waited_for() {
        let (g, r) = (seeded(), Ready::new());
        r.fill(0, &g, &mut [0; 16], |_| {});
        let held = r.0[0].lock();
        let (mut a, mut b) = ([0u8; 16], [0u8; 16]);
        r.fill(0, &g, &mut a, |_| {});
        r.fill(0, &g, &mut b, |_| {});
        assert_eq!(made(&g), 3);
        assert_ne!(a, b);
        assert_eq!(held.used, 16, "the holder's slot was touched");
    }

    #[test]
    fn what_user_space_writes_is_in_the_next_byte() {
        let (g, r) = (seeded(), Ready::new());
        r.fill(0, &g, &mut [0; 16], |_| {});
        g.contribute(b"written to /dev/random");
        r.fill(0, &g, &mut [0; 16], |_| {});
        assert_eq!(made(&g), 2, "bytes from before the write were handed out");
    }

    /// A write that lands while the bytes are being made is not in them.
    #[test]
    fn bytes_made_around_a_write_are_not_kept() {
        let (g, r) = (seeded(), Ready::new());
        r.fill(0, &g, &mut [0; 16], |g| g.contribute(b"meanwhile"));
        r.fill(0, &g, &mut [0; 16], |_| {});
        assert_eq!(made(&g), 2);
    }

    #[test]
    fn each_cpu_has_its_own_and_any_number_is_one() {
        let (g, r) = (seeded(), Ready::new());
        for cpu in [0, MAX_CORE_NUM - 1, MAX_CORE_NUM + 1, usize::MAX - 2] {
            r.fill(cpu, &g, &mut [0; 8], |_| {});
        }
        assert_eq!(made(&g), 4);
    }

    /// Threads that all look in one slot, which is worse than what a CPU
    /// number read just before a migration does.
    #[test]
    fn threads_on_one_slot_never_get_the_same_bytes() {
        let shared = Arc::new((seeded(), Ready::new()));
        let drawers: Vec<_> = (0..4)
            .map(|_| {
                let s = shared.clone();
                std::thread::spawn(move || {
                    (0..5_000)
                        .map(|_| {
                            let mut b = [0u8; 16];
                            s.1.fill(0, &s.0, &mut b, |_| {});
                            b
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let all: Vec<_> = drawers
            .into_iter()
            .flat_map(|d| d.join().unwrap())
            .collect();
        let unique: BTreeSet<_> = all.iter().collect();
        assert_eq!(unique.len(), all.len(), "the same bytes came out twice");
    }
}
