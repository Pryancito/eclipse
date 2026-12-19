use alloc::vec::Vec;
use core::marker::PhantomData;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// One line naming a queue whose `size` and backing-slice length disagree.
/// Budgeted, allocation-free and lock-free: it runs on the IPI drain path with
/// interrupts already off.
#[cold]
#[inline(never)]
fn report_size_mismatch(len: usize, size: usize) {
    use core::sync::atomic::AtomicU32;
    static REPORTED: AtomicU32 = AtomicU32::new(0);
    if REPORTED.fetch_add(1, Ordering::Relaxed) >= 4 {
        return;
    }
    crate::console::serial_write_fmt_spin(format_args!(
        "\n[mpsc] CORRUPTED QUEUE: backing slice len={} but size={} — the ring's \
         own fields have been overwritten. The queue is poisoned: nothing more \
         is written to or read from it, and every drain of it is a full flush.\n",
        len, size,
    ));
}

/// How many turns of an IRQs-off spin go by between drains of this CPU's own
/// pending IPI work. `lock::pump`'s contract asks for a coarse cadence: the
/// call is a single relaxed load when no pump is installed and one
/// queue-pointer compare when the queue is empty, but it is not free, and a
/// wait this short usually ends before the first drain is due.
const PUMP_SPIN_INTERVAL: u32 = 512;

/// Drain this CPU's own pending IPI work while spinning. The host build has no
/// interrupts to be deaf to, so the test seam counts the calls instead --
/// which is the only way to see from a test that the spin pumps at all.
#[cfg(not(test))]
#[inline]
fn pump_while_spinning() {
    lock::pump();
}

#[cfg(test)]
fn pump_while_spinning() {
    PUMPS.with(|c| c.set(c.get() + 1));
}

#[cfg(test)]
std::thread_local! {
    /// Calls to [`pump_while_spinning`] **on this thread**. Per thread and not
    /// global on purpose: one host thread stands for one CPU, exactly as the
    /// rest of this crate's host seams do, so a test reads only its own spin
    /// and cannot be moved by whatever else the test binary is running.
    static PUMPS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

/// How many times this thread drained while spinning in [`MpscQueue::commit_entry`].
#[cfg(test)]
fn pumps_on_this_thread() -> usize {
    PUMPS.with(|c| c.get())
}

/// Count one turn of the spin. The **pair** (turns, drains) is the rule this
/// loop obeys, and the rule is a ratio: a test that only counts the drains
/// cannot tell a coarse cadence from one that fires on every single turn, and
/// firing on every turn puts the drain back on the hot path this cadence
/// exists to keep it off. No-op outside the tests.
#[cfg(not(test))]
#[inline(always)]
fn note_spin() {}

#[cfg(test)]
fn note_spin() {
    SPINS.with(|c| c.set(c.get() + 1));
    ON_SPIN.with(|h| {
        if let Some(f) = h.borrow_mut().as_mut() {
            f();
        }
    });
}

#[cfg(test)]
std::thread_local! {
    static SPINS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// Run on every turn of this thread's spin, after it is counted: what
    /// lets a test end the wait on an exact turn, instead of guessing how
    /// many turns a sleeping peer is worth.
    static ON_SPIN: core::cell::RefCell<Option<std::boxed::Box<dyn FnMut()>>> =
        const { core::cell::RefCell::new(None) };
}

/// Turns this thread has spun in [`MpscQueue::commit_entry`].
#[cfg(test)]
fn spins_on_this_thread() -> usize {
    SPINS.with(|c| c.get())
}

/// Bounded multi-producer single-consumer ring.
///
/// Producers reserve a slot with [`reserve`](Self::reserve) (CAS on `phead`),
/// write the payload through the [`Reservation`], then commit it, which spins
/// until `ptail == idx` and only then publishes. Commits may finish out of
/// order at the callers, but the publish order stays strict — a later index
/// never advances `ptail` past a still-uncommitted predecessor.
///
/// The old implementation abandoned the commit after 100 spins (`return false`),
/// leaving a reserved-never-published slot that froze `ptail` forever and
/// forced the IPI path into perpetual overflow — a root cause of TLB-shootdown
/// starvation under SMP.
///
/// # Memory model
///
/// The ring keeps a raw base pointer and a length, never a `&mut [T]`. It used
/// to hold `UnsafeCell<&mut [T]>` and hand out `&mut T` from `&self`
/// (`entry_at`): every producer made a `&mut` to the **whole** slice to reach
/// its own slot, so two producers on two CPUs held overlapping exclusive
/// borrows at once. Disjoint slots do not make that sound — `UnsafeCell`
/// permits mutation through `&self`, not aliased `&mut` — and it is the kind
/// of undefined behaviour the optimiser is entitled to exploit. Now:
///
/// * a slot is written only through its [`Reservation`], which exists once per
///   reserved index and is not `Clone`, so only the producer that won the CAS
///   for an index can write it, and only until it commits;
/// * a slot is read only by the consumer, for an index in `chead..ptail`, i.e.
///   one already committed and not yet given back to producers;
/// * both go through `ptr::write` / `ptr::read` on the one slot, and no
///   reference to a slot or to the slice is ever made.
///
/// # Corruption
///
/// `size` and the slice length are set once from one slice; if they ever
/// disagree a wild write has landed on the ring itself (it has been seen on
/// real hardware: two kernel pointers where the lengths should be). The ring
/// is then **poisoned** for good: no slot is written or read again, a
/// [`Reservation::write`] answers `false`, and [`read_entry`](Self::read_entry)
/// answers `None`. The consumer must treat a `None` as "a request I cannot
/// see" — on the TLB-shootdown path that is a full flush — and never as an
/// empty or completed one. (An earlier version handed out a shared scratch
/// slot instead, which two producers overwrote and the consumer then read as
/// real requests: the shootdown of one page was acknowledged by a flush of
/// another.)
pub struct MpscQueue<'a, T: Copy> {
    pub size: usize,
    pub chead: AtomicUsize,
    pub phead: AtomicUsize,
    pub ptail: AtomicUsize,
    /// First slot of the backing storage. Only ever offset by an index below
    /// `len` and accessed one slot at a time (see the type's docs).
    base: NonNull<T>,
    /// Length of the backing storage, kept apart from `size` on purpose: the
    /// two are the corruption check. Atomic only so a test can corrupt it
    /// through `&self`, as a wild write would; read `Relaxed` (a plain load).
    len: AtomicUsize,
    /// Sticky: the ring was found corrupt, or a producer committed a slot it
    /// had not written. Set before the commit that publishes such a slot.
    poisoned: AtomicBool,
    _storage: PhantomData<&'a mut [T]>,
}

// SAFETY: the storage is reached only through the protocol in the type's
// docs: one writer per reserved slot (the `Reservation`), reads only of
// committed slots, and the atomics order the two. No `T: Send` bound, as
// before: the mock disk's entries carry a raw completion pointer whose
// cross-CPU use is that ring's own contract.
#[allow(unsafe_code)]
unsafe impl<'a, T: Copy> Sync for MpscQueue<'a, T> {}
#[allow(unsafe_code)]
unsafe impl<'a, T: Copy> Send for MpscQueue<'a, T> {}

/// One reserved slot of an [`MpscQueue`]: the only handle that may write it.
///
/// Committing publishes the slot; dropping it uncommitted commits it anyway,
/// because a reserved slot that is never committed freezes `ptail` for every
/// later producer. A slot published that way, or one whose write failed, has
/// poisoned the ring first, so the consumer never mistakes it for a request.
#[must_use = "a reservation must be written and committed"]
pub struct Reservation<'q, 'a, T: Copy> {
    queue: &'q MpscQueue<'a, T>,
    idx: usize,
    written: bool,
    committed: bool,
}

impl<'q, 'a, T: Copy> Reservation<'q, 'a, T> {
    /// The ring index this reservation owns.
    pub fn index(&self) -> usize {
        self.idx
    }

    /// Write the payload. `false`, and nothing written, when the ring is
    /// corrupt: the caller must then account for a request that will not be
    /// seen (the IPI path notes an overflow, i.e. a full flush).
    pub fn write(&mut self, value: T) -> bool {
        let Some(slot) = self.queue.slot(self.idx) else {
            return false;
        };
        // SAFETY: `slot` is in bounds (checked by `slot`). This reservation
        // is the only one for `idx` (the CAS in `alloc_entry` handed it out
        // once), and the consumer is done with the slot's previous lap:
        // `alloc_entry` only reserves `idx < chead + size`, so the previous
        // occupant `idx - size` is below `chead`, already consumed. Nothing
        // else reads or writes this slot until the commit below publishes it.
        #[allow(unsafe_code)]
        unsafe {
            slot.as_ptr().write(value)
        };
        self.written = true;
        true
    }

    /// Publish the slot (see [`MpscQueue::commit_entry`]). Returns whether
    /// the payload was written, i.e. whether the consumer will see it.
    pub fn commit(mut self) -> bool {
        self.finish();
        self.written
    }

    fn finish(&mut self) {
        if self.committed {
            return;
        }
        self.committed = true;
        if !self.written {
            // Before the commit: a consumer that sees the slot published
            // (`ptail` Acquire) sees the poison too.
            self.queue.poisoned.store(true, Ordering::SeqCst);
        }
        self.queue.commit_entry(self.idx);
    }
}

impl<'q, 'a, T: Copy> Drop for Reservation<'q, 'a, T> {
    fn drop(&mut self) {
        self.finish();
    }
}

impl<'a, T: Copy> MpscQueue<'a, T> {
    pub fn new(queue: &'a mut [T]) -> Self {
        assert!(!queue.is_empty(), "MpscQueue needs a non-empty buffer");
        let len = queue.len();
        Self {
            size: len,
            chead: AtomicUsize::new(0),
            phead: AtomicUsize::new(0),
            ptail: AtomicUsize::new(0),
            // The borrow is turned into a raw pointer once and never used
            // again as a reference.
            base: NonNull::from(queue).cast::<T>(),
            len: AtomicUsize::new(len),
            poisoned: AtomicBool::new(false),
            _storage: PhantomData,
        }
    }

    /// The slot `idx` maps to, or `None` when the ring is no longer
    /// trustworthy.
    ///
    /// This is the TLB-shootdown drain path: `tlb_shootdown_ack_on` reaches it
    /// from `TicketMutex::lock`'s spin pump, i.e. from inside every contended
    /// lock acquire in the kernel, with that lock's interrupts already off. A
    /// panic there can never be contained by `oops` — it is guaranteed to be
    /// holding a lock — so it takes the machine down and buries whatever
    /// caused it. Hence no indexing that can panic, and no pointer the queue
    /// cannot vouch for: when `len` and `size` disagree *neither* bound may be
    /// used (both observed values were kernel addresses), so the ring is
    /// poisoned instead.
    fn slot(&self, idx: usize) -> Option<NonNull<T>> {
        if self.poisoned.load(Ordering::Acquire) {
            return None;
        }
        let len = self.len.load(Ordering::Relaxed);
        if len != self.size || len == 0 {
            report_size_mismatch(len, self.size);
            self.poisoned.store(true, Ordering::SeqCst);
            return None;
        }
        // SAFETY: `idx % len < len`, and `base..base + len` is the storage
        // `new` was given.
        #[allow(unsafe_code)]
        Some(unsafe { self.base.add(idx % len) })
    }

    /// Whether the ring has been poisoned (see the type's docs).
    pub fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire)
    }

    /// Read committed entry `idx`. Consumer only.
    ///
    /// `None` when `idx` is not in `chead..ptail` or the ring is poisoned:
    /// the request is there, and its payload cannot be known. A consumer
    /// must not treat `None` as "nothing was asked".
    pub fn read_entry(&self, idx: usize) -> Option<T> {
        // `ptail` first and Acquire: it is what publishes the producer's
        // write (and a poison set before that commit).
        let ptail = self.ptail();
        let chead = self.chead();
        if idx < chead || idx >= ptail {
            return None;
        }
        let slot = self.slot(idx)?;
        // SAFETY: the slot is in bounds, and `chead <= idx < ptail` means it
        // was committed and has not been handed back to producers: a
        // producer can only reach this slot again once `chead` passes `idx`,
        // which only the (single) consumer does, after this read.
        #[allow(unsafe_code)]
        Some(unsafe { slot.as_ptr().read() })
    }

    pub fn chead(&self) -> usize {
        self.chead.load(Ordering::Acquire)
    }

    pub fn phead(&self) -> usize {
        self.phead.load(Ordering::Acquire)
    }

    pub fn ptail(&self) -> usize {
        self.ptail.load(Ordering::Acquire)
    }

    /// Reserve the next slot, or `None` when the ring is full.
    pub fn reserve(&self) -> Option<Reservation<'_, 'a, T>> {
        let idx = self.alloc_entry()?;
        Some(Reservation {
            queue: self,
            idx,
            written: false,
            committed: false,
        })
    }

    /// Reserve an index without a handle to write it. The slot is published
    /// by [`commit_entry`](Self::commit_entry) with whatever it held, so this
    /// is for the index protocol itself (and its tests); producers use
    /// [`reserve`](Self::reserve).
    pub fn alloc_entry(&self) -> Option<usize> {
        loop {
            let chead = self.chead();
            let phead = self.phead();
            if phead.saturating_sub(chead) < self.size {
                if self
                    .phead
                    .compare_exchange(phead, phead + 1, Ordering::SeqCst, Ordering::Relaxed)
                    .is_ok()
                {
                    break Some(phead);
                }
            } else {
                // notify consumer ?
                break None;
            }
        }
    }

    /// Publish slot `idx`. Spins until `ptail == idx`, then advances `ptail`.
    ///
    /// Always returns `true`. Never abandons a reserved slot — the old
    /// 100-spin cap left holes that froze `ptail` permanently.
    ///
    /// The spin drains this CPU's own pending IPI work every
    /// [`PUMP_SPIN_INTERVAL`] turns, for the reason `lock::pump` gives.
    ///
    /// A producer gets here from `send_ipi`, which runs with whatever interrupt
    /// state its caller had -- and the callers that reach it in volume are
    /// page-table operations holding a `lock::Mutex`, whose `push_off` has
    /// already turned interrupts off. A CPU spinning here in that state cannot
    /// take the shootdown IPI, and a peer that spin-waits for its
    /// acknowledgement burns its whole budget: the `slow ack wait
    /// spins=16777216` wedge, which on riscv64 and aarch64 has no NMI rescue
    /// behind it. Where interrupts do happen to be on the drain is redundant
    /// and harmless -- the handler would have done it -- which is why the
    /// cadence, and not the interrupt state, is what this loop checks.
    ///
    /// This is one of the places `lock::pump`'s own list of IRQs-off spinners
    /// did not name, and it is the one inside the shootdown machinery itself.
    pub fn commit_entry(&self, idx: usize) -> bool {
        let mut spins: u32 = 0;
        while self.ptail() != idx {
            spins = spins.wrapping_add(1);
            note_spin();
            if spins.is_multiple_of(PUMP_SPIN_INTERVAL) {
                pump_while_spinning();
            }
            core::hint::spin_loop();
        }
        self.ptail.fetch_add(1, Ordering::SeqCst);
        true
    }

    /// Take every committed entry. Entries whose payload cannot be read (a
    /// poisoned ring) are left out, and [`is_poisoned`](Self::is_poisoned)
    /// says so; their indices are consumed all the same.
    pub fn consume_entrys(&self) -> Vec<(usize, T)> {
        let mut vec = Vec::new();
        let chead = self.chead();
        let ptail = self.ptail();
        for idx in chead..ptail {
            if let Some(entry) = self.read_entry(idx) {
                vec.push((idx, entry));
            }
        }
        self.chead.store(ptail, Ordering::Release);
        vec
    }

    /// Drop all pending entries without allocating (advance the consumer head to
    /// the producer tail). Used on the TLB-shootdown path, which runs while
    /// holding the page-table / VMAR spinlocks where a heap allocation
    /// (`consume_entrys`' `Vec`) would be both wasteful and a lock-ordering
    /// hazard. Returns `true` if any entry was discarded.
    pub fn discard_entrys(&self) -> bool {
        let ptail = self.ptail();
        let chead = self.chead.swap(ptail, Ordering::Release);
        chead != ptail
    }

    /// Overwrite the ring's length with `len`, as a wild write would. Test
    /// seam for the corruption paths, here and in `common::ipi`.
    #[cfg(test)]
    pub(crate) fn corrupt_len_for_test(&self, len: usize) {
        self.len.store(len, Ordering::Relaxed);
    }

    /// Undo [`corrupt_len_for_test`](Self::corrupt_len_for_test) and the
    /// poison, for a test that corrupted one of the kernel's static rings.
    #[cfg(test)]
    pub(crate) fn heal_for_test(&self) {
        self.len.store(self.size, Ordering::Relaxed);
        self.poisoned.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn out_of_order_commit_publishes_in_index_order() {
        let buf = Box::leak(Box::new([0u32; 8]));
        let q = MpscQueue::new(buf);
        let mut a = q.reserve().unwrap();
        let mut b = q.reserve().unwrap();
        assert_eq!(a.index(), 0);
        assert_eq!(b.index(), 1);
        assert!(a.write(10));
        assert!(b.write(20));
        thread::scope(|s| {
            // Commit B in a side thread — it blocks until A publishes slot 0.
            let t = s.spawn(move || assert!(b.commit()));
            assert_eq!(q.ptail(), 0);
            assert!(a.commit());
            t.join().unwrap();
        });
        assert_eq!(q.ptail(), 2);
        let got = q.consume_entrys();
        assert_eq!(got, vec![(0, 10), (1, 20)]);
    }

    #[test]
    fn a_producer_waiting_on_a_peer_drains_its_own_ipi_work() {
        // The wedge this guards: a producer reaches `commit_entry` from
        // `send_ipi` with interrupts off, so every turn it spins here is a
        // turn it cannot take a TLB-shootdown IPI, and the peer waiting for
        // its acknowledgement has a budget and, on riscv64 and aarch64, no
        // NMI rescue when that budget runs out.
        let buf = Box::leak(Box::new([0u32; 8]));
        let q = Arc::new(MpscQueue::new(buf));
        let a = q.alloc_entry().unwrap();
        let b = q.alloc_entry().unwrap();
        let q2 = q.clone();
        // The peer holds its earlier reservation long enough that the waiter
        // has to cross the pump interval many times over. A slower machine
        // only spins more, never fewer, so the bound holds either way.
        let t = thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            assert!(q2.commit_entry(a));
        });
        let (pumps_before, spins_before) = (pumps_on_this_thread(), spins_on_this_thread());
        assert!(q.commit_entry(b));
        let pumps = pumps_on_this_thread() - pumps_before;
        let spins = spins_on_this_thread() - spins_before;
        t.join().unwrap();
        assert!(
            pumps > 0,
            "a commit that waited 30 ms drained nothing in {} turns",
            spins,
        );
        // And the other side of the rule: the drain is a cadence, not a thing
        // this loop does on every turn. Asserting the ratio and not just the
        // count is what tells the two apart.
        assert!(
            pumps <= spins / PUMP_SPIN_INTERVAL as usize + 1,
            "drained {} times in {} turns, which is not a cadence of {}",
            pumps,
            spins,
            PUMP_SPIN_INTERVAL,
        );
        assert_eq!(q.ptail(), 2);
    }

    #[test]
    fn a_commit_that_does_not_wait_pumps_nothing() {
        // The other half of the cadence: the overwhelmingly common commit
        // publishes on its first look and must not pay for the drain.
        let buf = Box::leak(Box::new([0u32; 8]));
        let q = MpscQueue::new(buf);
        let a = q.alloc_entry().unwrap();
        let before = pumps_on_this_thread();
        assert!(q.commit_entry(a));
        assert_eq!(pumps_on_this_thread(), before);
    }

    /// Drains during one `commit_entry` that waits behind a peer which
    /// commits on exactly the waiter's `turns`-th turn.
    fn pumps_when_the_peer_commits_on_turn(turns: usize) -> (usize, usize) {
        let buf = Box::leak(Box::new([0u32; 8]));
        let q = Arc::new(MpscQueue::new(buf));
        let a = q.alloc_entry().unwrap();
        let b = q.alloc_entry().unwrap();
        let peer = q.clone();
        let mut seen = 0;
        ON_SPIN.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                seen += 1;
                if seen == turns {
                    // Slot `a` is next, so this commit does not spin.
                    assert!(peer.commit_entry(a));
                }
            }))
        });
        let (pumps, spins) = (pumps_on_this_thread(), spins_on_this_thread());
        assert!(q.commit_entry(b));
        ON_SPIN.with(|h| *h.borrow_mut() = None);
        assert_eq!(q.ptail(), 2);
        (
            pumps_on_this_thread() - pumps,
            spins_on_this_thread() - spins,
        )
    }

    #[test]
    fn the_first_drain_comes_due_a_whole_interval_in() {
        // The counter is bumped before the test, so turn 512 is the first
        // drain and not turn 0 -- a cadence that fired on the first turn
        // would put the drain on the path of every briefly contended
        // commit, which is the one this must stay off. An earlier version
        // of this test asserted `512.is_multiple_of(512)` and called no
        // code; this one waits in the real loop for an exact number of
        // turns.
        assert_eq!(pumps_when_the_peer_commits_on_turn(1), (0, 1));
        let n = PUMP_SPIN_INTERVAL as usize;
        assert_eq!(pumps_when_the_peer_commits_on_turn(n - 1), (0, n - 1));
        assert_eq!(pumps_when_the_peer_commits_on_turn(n), (1, n));
        assert_eq!(pumps_when_the_peer_commits_on_turn(2 * n), (2, 2 * n));
    }

    #[test]
    fn commit_never_freezes_ptail_under_racing_producers() {
        const N: usize = 16;
        const ROUNDS: usize = 4_000;
        let buf = Box::leak(vec![0usize; N].into_boxed_slice());
        let queue = Arc::new(MpscQueue::new(buf));
        let stop = Arc::new(core::sync::atomic::AtomicBool::new(false));
        let producers = 8usize;

        let q_cons = queue.clone();
        let stop_cons = stop.clone();
        let consumer = thread::spawn(move || {
            while !stop_cons.load(Ordering::Relaxed) {
                let _ = q_cons.consume_entrys();
                thread::yield_now();
            }
            let _ = q_cons.consume_entrys();
        });

        let mut handles = Vec::new();
        for p in 0..producers {
            let q = queue.clone();
            handles.push(thread::spawn(move || {
                for i in 0..ROUNDS {
                    loop {
                        if let Some(mut r) = q.reserve() {
                            assert!(r.write(p * ROUNDS + i));
                            assert!(r.commit(), "a written slot is published as written");
                            break;
                        }
                        thread::yield_now();
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        consumer.join().unwrap();

        assert_eq!(
            queue.ptail(),
            queue.phead(),
            "after all producers join, ptail must equal phead (no frozen hole)"
        );
        assert_eq!(queue.chead(), queue.ptail());
    }

    /// Eight producers and a consumer at once, on a ring small enough that
    /// every slot is reused hundreds of times. Each producer writes its own
    /// sequence; the consumer must see every producer's sequence complete, in
    /// order, with no value twice and none missing. A producer that wrote a
    /// slot reserved by another (or a consumer that read a slot before its
    /// commit) shows up here as a duplicate, a gap or a reordering.
    #[test]
    fn eight_producers_and_a_live_consumer_lose_and_duplicate_nothing() {
        const PRODUCERS: usize = 8;
        const ROUNDS: usize = 5_000;
        const N: usize = 8;
        let buf = Box::leak(vec![(0usize, 0usize); N].into_boxed_slice());
        let q = MpscQueue::new(buf);
        let done = core::sync::atomic::AtomicUsize::new(0);
        let mut next = [0usize; PRODUCERS];
        let mut seen = 0usize;
        thread::scope(|s| {
            for p in 0..PRODUCERS {
                let (q, done) = (&q, &done);
                s.spawn(move || {
                    for i in 0..ROUNDS {
                        let mut r = loop {
                            if let Some(r) = q.reserve() {
                                break r;
                            }
                            thread::yield_now();
                        };
                        assert!(r.write((p, i)));
                        assert!(r.commit());
                    }
                    done.fetch_add(1, Ordering::SeqCst);
                });
            }
            loop {
                let finished = done.load(Ordering::SeqCst) == PRODUCERS;
                for (_, (p, i)) in q.consume_entrys() {
                    assert_eq!(
                        i, next[p],
                        "producer {}: got {}, expected {}",
                        p, i, next[p]
                    );
                    next[p] += 1;
                    seen += 1;
                }
                if finished && q.chead() == q.ptail() {
                    break;
                }
                thread::yield_now();
            }
        });
        assert_eq!(seen, PRODUCERS * ROUNDS);
        assert!(next.iter().all(|&n| n == ROUNDS));
        assert!(q.phead() >= N * 100, "the ring wrapped many times over");
        assert!(!q.is_poisoned());
    }

    /// A full ring refuses a reservation, and takes them again once drained,
    /// lap after lap, with the payloads of each lap intact.
    #[test]
    fn a_full_ring_refuses_then_recovers_after_a_drain() {
        let buf = Box::leak(Box::new([0u32; 4]));
        let q = MpscQueue::new(buf);
        for lap in 0..50u32 {
            for k in 0..4 {
                let mut r = q.reserve().expect("room for the whole ring");
                assert!(r.write(lap * 10 + k));
                assert!(r.commit());
            }
            assert!(
                q.reserve().is_none(),
                "lap {}: a fifth reservation fit in 4 slots",
                lap
            );
            let got: Vec<u32> = q.consume_entrys().into_iter().map(|(_, v)| v).collect();
            assert_eq!(got, (0..4).map(|k| lap * 10 + k).collect::<Vec<_>>());
        }
    }

    /// The consumer reads only what is committed: a slot reserved and written
    /// but not committed yet is not readable, and neither is one already
    /// consumed.
    #[test]
    fn only_committed_unconsumed_slots_are_readable() {
        let buf = Box::leak(Box::new([0u32; 4]));
        let q = MpscQueue::new(buf);
        let mut r = q.reserve().unwrap();
        assert!(r.write(7));
        assert_eq!(q.read_entry(0), None, "read before the commit");
        assert!(r.commit());
        assert_eq!(q.read_entry(0), Some(7));
        assert_eq!(q.read_entry(1), None, "past ptail");
        q.consume_entrys();
        assert_eq!(q.read_entry(0), None, "already consumed");
    }

    /// A ring whose own length was overwritten neither writes nor reads, and
    /// says so: the producer learns its request was not stored, the consumer
    /// learns there are requests it cannot see, and the indices still move so
    /// nobody waits on a hole. What it must never do again is what the old
    /// shared scratch slot did: hand two requests one place to live and the
    /// consumer the survivor, twice.
    #[test]
    fn a_corrupted_ring_poisons_itself_instead_of_sharing_a_scratch_slot() {
        let buf = Box::leak(Box::new([0u32; 8]));
        let q = MpscQueue::new(buf);
        q.corrupt_len_for_test(0xffff_ff00_2186_88e0);
        let mut a = q.reserve().unwrap();
        let mut b = q.reserve().unwrap();
        assert!(!a.write(0xA), "the write to a corrupted ring was accepted");
        assert!(!b.write(0xB), "the write to a corrupted ring was accepted");
        assert!(
            !a.commit(),
            "a commit of an unwritten slot claimed delivery"
        );
        assert!(!b.commit());
        assert!(q.is_poisoned());
        assert_eq!(q.ptail(), 2, "the indices still advance: no frozen hole");
        assert_eq!(q.read_entry(0), None);
        assert_eq!(q.read_entry(1), None);
        assert!(
            q.consume_entrys().is_empty(),
            "the consumer was handed made-up entries"
        );
        assert_eq!(q.chead(), 2);
        // Stays poisoned even if the length is "repaired" by another stray
        // write: nothing in it can be trusted any more.
        q.corrupt_len_for_test(8);
        let mut c = q.reserve().unwrap();
        assert!(!c.write(0xC));
        drop(c);
        assert!(q.consume_entrys().is_empty());
    }

    /// A reservation dropped without a write still publishes its index (or
    /// every later producer would wait for it forever), and poisons the ring
    /// first, so the consumer does not read last lap's payload as new.
    #[test]
    fn a_reservation_dropped_unwritten_publishes_and_poisons() {
        let buf = Box::leak(Box::new([0u32; 4]));
        let q = MpscQueue::new(buf);
        let mut r = q.reserve().unwrap();
        assert!(r.write(1));
        assert!(r.commit());
        q.consume_entrys();
        drop(q.reserve().unwrap());
        assert_eq!(q.ptail(), 2);
        assert!(q.is_poisoned());
        assert_eq!(q.read_entry(1), None);
    }
}
