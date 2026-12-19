//! A corrupted IPI ring must never acknowledge a TLB invalidation that was
//! not done. In a file of its own to keep `ipi.rs` under the file-size
//! ceiling (`cargo test -p xtask tamano`).
//!
//! The hole this pins: `MpscQueue::entry_at` used to answer a corrupted ring
//! with one shared scratch slot. Two shootdowns (page A, then page B) were
//! both "written" there, B overwrote A, the drain read B twice, invalidated
//! B only, and still published the watermark past both: the initiator of A
//! took that for its acknowledgement and freed a frame the target CPU still
//! mapped. Now the ring poisons itself, the drain cannot read the entries,
//! and an entry it cannot read is serviced by a full flush that happens
//! before the watermark covering it moves.

use super::*;
use crate::imp::vm::flush_probe;
use alloc::sync::Arc;

const VPN_A: usize = 0xa000;
const VPN_B: usize = 0xb000;

/// CPUs `0..n` online and taking IPIs, with empty queues, matching
/// watermarks, no overflow demand and an empty flush log. Puts the masks
/// back, and heals every ring it poisoned, on drop.
struct Box2 {
    cpus: usize,
    ready: u64,
    online: u64,
}

impl Box2 {
    fn with(cpus: usize) -> Self {
        let me = Box2 {
            cpus,
            ready: IPI_READY.load(Ordering::Acquire),
            online: CPU_ONLINE.load(Ordering::Acquire),
        };
        for cpu in 0..cpus {
            reset(cpu);
        }
        let mask = (1u64 << cpus) - 1;
        IPI_READY.store(mask, Ordering::Release);
        CPU_ONLINE.store(mask, Ordering::Release);
        flush_probe::reset();
        me
    }
}

impl Drop for Box2 {
    fn drop(&mut self) {
        for cpu in 0..self.cpus {
            ipi_queue(cpu).unwrap().heal_for_test();
            reset(cpu);
        }
        IPI_READY.store(self.ready, Ordering::Release);
        CPU_ONLINE.store(self.online, Ordering::Release);
        flush_probe::reset();
    }
}

fn reset(cpu: usize) {
    let q = ipi_queue(cpu).unwrap();
    q.discard_entrys();
    SHOOTDOWN_SEQ[cpu].store(q.ptail() as u64, Ordering::SeqCst);
    IPI_OVERFLOW_ACK[cpu].store(
        IPI_OVERFLOW_GEN[cpu].load(Ordering::SeqCst),
        Ordering::SeqCst,
    );
    SHOOTDOWN_WAIT_MASK[cpu].store(0, Ordering::SeqCst);
    SHOOTDOWN_ACK_ACTIVE[cpu].store(false, Ordering::SeqCst);
    ACTIVE_VMTOKEN[cpu].store(0, Ordering::SeqCst);
    for target in 0..MAX_CORE_NUM {
        SHOOTDOWN_GOAL[cpu][target].store(0, Ordering::SeqCst);
    }
}

fn shoot(to: usize, vpn: usize) {
    let reason: IpiEntry = IpiReason::TlbShutdown { vpn }.into();
    assert!(publish_ipi_entry(to, reason));
}

fn seq(cpu: usize) -> u64 {
    SHOOTDOWN_SEQ[cpu].load(Ordering::Acquire)
}

fn tail(cpu: usize) -> u64 {
    ipi_queue(cpu).unwrap().ptail() as u64
}

/// Drain `cpu`, checking from inside its (first) flush that the watermark has
/// not moved yet: the acknowledgement must come after the flush, never
/// before. Answers the flushes the drain made.
fn drain_checking_order(cpu: usize) -> alloc::vec::Vec<Option<usize>> {
    flush_probe::reset();
    let before = seq(cpu);
    let seen_inside = Arc::new(AtomicU64::new(u64::MAX));
    let probe = seen_inside.clone();
    flush_probe::during_next_flush(move || {
        probe.store(SHOOTDOWN_SEQ[cpu].load(Ordering::SeqCst), Ordering::SeqCst);
    });
    tlb_shootdown_ack_on(cpu);
    assert_eq!(
        seen_inside.load(Ordering::SeqCst),
        before,
        "the watermark moved before (or without) the flush that justifies it"
    );
    flush_probe::flushes()
}

#[test]
fn two_pages_shot_down_into_a_corrupted_ring_get_a_full_flush_before_the_ack() {
    let _g = test_lock();
    let _box = Box2::with(2);
    let q = ipi_queue(1).unwrap();
    q.corrupt_len_for_test(0xffff_ff00_2186_88e0);
    let gen_before = IPI_OVERFLOW_GEN[1].load(Ordering::SeqCst);
    shoot(1, VPN_A);
    shoot(1, VPN_B);
    assert!(q.is_poisoned(), "the corruption was not detected");
    assert!(
        IPI_OVERFLOW_GEN[1].load(Ordering::SeqCst) >= gen_before + 2,
        "a request the ring refused was not noted as an overflow"
    );
    let goal = tail(1);
    assert!(seq(1) < goal, "acknowledged before any drain ran");
    let flushes = drain_checking_order(1);
    assert_eq!(
        flushes,
        alloc::vec![None],
        "a corrupted ring must cost exactly one full flush, and no per-page \
         invalidation of whatever page a scratch slot happened to hold"
    );
    assert_eq!(seq(1), goal, "the full flush covers both requests");
    assert!(!overflow_pending(1));
}

/// The ring is corrupted *after* both requests were stored correctly, so no
/// producer noted an overflow: the drain alone has to notice it cannot read
/// them, and must still not take them for an empty queue.
#[test]
fn a_ring_corrupted_after_the_publish_is_still_drained_by_a_full_flush() {
    let _g = test_lock();
    let _box = Box2::with(2);
    shoot(1, VPN_A);
    shoot(1, VPN_B);
    assert!(!overflow_pending(1));
    ipi_queue(1).unwrap().corrupt_len_for_test(0);
    let goal = tail(1);
    let flushes = drain_checking_order(1);
    assert_eq!(flushes, alloc::vec![None]);
    assert_eq!(seq(1), goal);
    // Not a precise flush of B (or A) only, the failure the scratch slot had.
    assert!(!flushes.contains(&Some(VPN_A << 12)));
    assert!(!flushes.contains(&Some(VPN_B << 12)));
}

/// The whole contract, end to end: an initiator flushing page A on a target
/// whose ring is corrupt does not return until the target has full-flushed.
#[test]
fn an_initiator_is_not_released_by_a_corrupted_target_before_its_full_flush() {
    let _g = test_lock();
    let _box = Box2::with(2);
    ipi_queue(1).unwrap().corrupt_len_for_test(3);
    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    let t = std::thread::spawn(move || {
        remote_flush_tlb_on(0, Some(VPN_A << 12), None);
        flag.store(true, Ordering::SeqCst);
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while shootdown_wait_mask(0) == 0 {
        assert!(!done.load(Ordering::SeqCst), "returned before any ack");
        assert!(std::time::Instant::now() < deadline, "never waited");
        std::thread::yield_now();
    }
    assert!(!done.load(Ordering::SeqCst));
    flush_probe::reset();
    tlb_shootdown_ack_on(1);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !done.load(Ordering::SeqCst) {
        assert!(std::time::Instant::now() < deadline, "never released");
        std::thread::yield_now();
    }
    t.join().unwrap();
    assert!(
        flush_probe::saw_full_flush(),
        "the initiator was released without the target's full flush"
    );
}

/// Eight producers on eight host threads (eight CPU ids) shooting pages down
/// at two receivers at once, one of them corrupted half-way. The healthy one
/// is serviced as usual; the corrupted one only ever by full flushes; and
/// neither watermark ever runs ahead of what its flushes covered.
#[test]
fn many_producers_and_two_receivers_one_of_them_corrupted() {
    let _g = test_lock();
    let _box = Box2::with(2);
    const PRODUCERS: usize = 8;
    const EACH: usize = 3; // 8 * 3 = 24 per ring: under REASON_SIZE, no overflow
    let corrupt_at = Arc::new(std::sync::Barrier::new(PRODUCERS + 1));
    let resume = Arc::new(std::sync::Barrier::new(PRODUCERS + 1));
    let threads: alloc::vec::Vec<_> = (0..PRODUCERS)
        .map(|p| {
            let (corrupt_at, resume) = (corrupt_at.clone(), resume.clone());
            std::thread::spawn(move || {
                for i in 0..EACH {
                    if i == 1 {
                        corrupt_at.wait();
                        resume.wait();
                    }
                    shoot(0, 0x100 + p * EACH + i);
                    shoot(1, 0x100 + p * EACH + i);
                }
            })
        })
        .collect();
    corrupt_at.wait();
    ipi_queue(1).unwrap().corrupt_len_for_test(usize::MAX);
    resume.wait();
    for t in threads {
        t.join().unwrap();
    }
    let (goal0, goal1) = (tail(0), tail(1));
    assert_eq!(goal0 - seq(0), (PRODUCERS * EACH) as u64);
    let flushes1 = drain_checking_order(1);
    assert!(flushes1.iter().all(|f| f.is_none()), "{:?}", flushes1);
    assert!(!flushes1.is_empty());
    assert_eq!(seq(1), goal1);
    let flushes0 = drain_checking_order(0);
    assert!(!flushes0.is_empty());
    assert_eq!(seq(0), goal0);
    assert!(!ipi_queue(0).unwrap().is_poisoned());
}
