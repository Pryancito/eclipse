//! Whether a kernel flush reached every CPU (`remote_flush_tlb_with`'s
//! answer), in a file of its own to keep `ipi.rs` under the file-size
//! ceiling (`cargo test -p xtask tamano`).
//!
//! The answer is what lets `stack_guard::mark_clean` forget dirty bits: a
//! CPU left out of the flush may keep a translation with D set and write the
//! page unrecorded, so "reached" must never be said of a flush that skipped
//! one.

use super::*;

/// Set both masks for a test and put them back after.
struct Masks {
    online: u64,
    ready: u64,
}

impl Masks {
    fn set(online: u64, ready: u64) -> Self {
        let me = Masks {
            online: CPU_ONLINE.load(Ordering::SeqCst),
            ready: IPI_READY.load(Ordering::SeqCst),
        };
        CPU_ONLINE.store(online, Ordering::SeqCst);
        IPI_READY.store(ready, Ordering::SeqCst);
        me
    }
}

impl Drop for Masks {
    fn drop(&mut self) {
        CPU_ONLINE.store(self.online, Ordering::SeqCst);
        IPI_READY.store(self.ready, Ordering::SeqCst);
    }
}

#[test]
fn a_flush_on_the_only_cpu_reaches_everyone() {
    let _g = test_lock();
    let _m = Masks::set(0b1, 0b1);
    assert!(remote_flush_tlb_with(0, None, None, Unused::FlushesLater));
}

#[test]
fn a_cpu_that_is_online_but_not_taking_ipis_is_not_reached() {
    // An AP between `secondary_init` and the boot `STARTED` flag: online,
    // interrupts off, never signalled. It has run kernel code on this page
    // table and may hold any kernel translation.
    let _g = test_lock();
    let _m = Masks::set(0b11, 0b01);
    assert!(!remote_flush_tlb_with(0, None, None, Unused::FlushesLater));
}

#[test]
fn a_single_online_cpu_that_is_not_us_is_not_reached() {
    // `cpu_id()` said 2 and only CPU 0 is online: the short-circuit for one
    // CPU flushes locally, which is not CPU 0's TLB.
    let _g = test_lock();
    let _m = Masks::set(0b1, 0b1);
    assert!(!remote_flush_tlb_with(2, None, None, Unused::FlushesLater));
}

#[test]
fn a_flush_every_cpu_acknowledged_reaches_everyone() {
    let _g = test_lock();
    let _m = Masks::set(0b11, 0b11);
    let done = alloc::sync::Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    let t = std::thread::spawn(move || {
        let reached = remote_flush_tlb_with(0, None, None, Unused::FlushesLater);
        flag.store(true, Ordering::SeqCst);
        reached
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !done.load(Ordering::SeqCst) {
        assert!(
            std::time::Instant::now() < deadline,
            "the flush never ended"
        );
        tlb_shootdown_ack_on(1);
        std::thread::yield_now();
    }
    assert!(t.join().unwrap());
    SHOOTDOWN_WAIT_MASK[0].store(0, Ordering::SeqCst);
}

// ── VM/TLB-001: a CPU the flush could not reach ─────────────────────────────
//
// The contract (`ipi_reach.rs`): when a shootdown returns, every CPU that may
// hold the old translation has flushed after the request, or a frame freed
// from then on is held until it has. These tests drive each way a flush can
// fall short and check that no frame reaches the allocator early.

use crate::mem::PhysFrame;
use crate::utils::test_frames;

/// Debt, held frames and injected send failures cleared, before and after.
struct Clean;

impl Clean {
    fn new() -> Self {
        reach::reset_debt();
        reach::FAIL_SEND.store(0, Ordering::SeqCst);
        reach::DEBT_ARMED.with(|armed| armed.set(true));
        test_frames::install();
        for cpu in 0..4 {
            IPI_OVERFLOW_ACK[cpu].store(
                IPI_OVERFLOW_GEN[cpu].load(Ordering::SeqCst),
                Ordering::SeqCst,
            );
            if let Some(q) = ipi_queue(cpu) {
                q.discard_entrys();
                SHOOTDOWN_SEQ[cpu].store(q.ptail() as u64, Ordering::SeqCst);
            }
        }
        Clean
    }
}

impl Drop for Clean {
    fn drop(&mut self) {
        reach::DEBT_ARMED.with(|armed| armed.set(false));
        reach::reset_debt();
        reach::FAIL_SEND.store(0, Ordering::SeqCst);
        SHOOTDOWN_WAIT_MASK[0].store(0, Ordering::SeqCst);
    }
}

/// Run a flush as CPU 0 on this thread (whose frees the debt applies to);
/// `step` plays the other CPUs on another thread until it ends (5 s at most).
fn flush_while(
    mut step: impl FnMut(u32) + Send + 'static,
    aspace: Option<usize>,
    unused: Unused,
) -> bool {
    let done = alloc::sync::Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    let t = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut round = 0;
        while !flag.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the flush never ended"
            );
            step(round);
            round += 1;
            std::thread::yield_now();
        }
    });
    let reached = remote_flush_tlb_with(0, Some(0x7000), aspace, unused);
    done.store(true, Ordering::SeqCst);
    t.join().unwrap();
    reached
}

// 1. Every CPU acknowledges: no debt, and a frame freed after it goes straight
//    back to the allocator.
#[test]
fn a_confirmed_shootdown_lets_the_frame_go_back_at_once() {
    let _g = test_lock();
    let _c = Clean::new();
    let _m = Masks::set(0b11, 0b11);
    let frame = PhysFrame::new().expect("arena");
    let before = test_frames::live_frames();
    assert!(flush_while(
        |_| tlb_shootdown_ack_on(1),
        None,
        Unused::FlushesLater
    ));
    assert!(!reach::owes(1));
    drop(frame);
    assert_eq!(test_frames::live_frames(), before - 1);
}

// 2. The IPI to a CPU that services IPIs cannot be sent. It used to be dropped
//    from the wait set and the flush returned as if done; now the flush waits
//    until that CPU drains its owed full flush (its timer tick does).
#[test]
fn a_cpu_whose_ipi_cannot_be_sent_is_waited_for_not_dropped() {
    let _g = test_lock();
    let _c = Clean::new();
    let _m = Masks::set(0b11, 0b11);
    reach::FAIL_SEND.store(0b10, Ordering::SeqCst);
    let flushed_before = IPI_OVERFLOW_ACK[1].load(Ordering::SeqCst);
    let reached = flush_while(
        |round| {
            // No interrupt arrives; only after a while does the "tick" drain.
            if round == 2000 {
                assert!(
                    overflow_pending(1),
                    "the unsent flush must be owed by cpu 1"
                );
                tlb_shootdown_ack_on(1);
            }
        },
        None,
        Unused::FlushesLater,
    );
    assert!(reached, "cpu 1 flushed, so the flush reached everyone");
    assert!(
        IPI_OVERFLOW_ACK[1].load(Ordering::SeqCst) > flushed_before,
        "by a full flush"
    );
    assert!(!reach::owes(1), "and nothing is left to hold frames for");
}

// 2b. The tick's pump pays the debt with no IPI: `tlb_shootdown_pump`'s test,
//     a queue peek, sees an owed overflow on an empty queue.
#[test]
fn the_debt_of_an_unsent_ipi_is_visible_to_the_tick_pump() {
    let _g = test_lock();
    let _c = Clean::new();
    let gen = reach::owe_unsent(1);
    assert!(overflow_pending(1));
    assert_eq!(ipi_queue(1).map(|q| q.chead() == q.ptail()), Some(true));
    tlb_shootdown_ack_on(1);
    assert!(IPI_OVERFLOW_ACK[1].load(Ordering::SeqCst) >= gen);
}

// 3. The IPI is sent and no acknowledgement comes: the flush keeps waiting
//    (it never returns early and frees nothing) until one does.
#[test]
fn a_missing_acknowledgement_is_waited_for() {
    let _g = test_lock();
    let _c = Clean::new();
    let _m = Masks::set(0b11, 0b11);
    let reached = flush_while(
        |round| {
            if round == 3000 {
                tlb_shootdown_ack_on(1);
            }
        },
        None,
        Unused::FlushesLater,
    );
    assert!(reached);
}

// 4 + 5. A CPU online but not servicing IPIs yet is missed: frames freed
//    afterwards are held, and go back (and can be handed out again) only once
//    it has flushed -- here by announcing itself ready.
#[test]
fn a_frame_freed_while_a_cpu_owes_the_flush_is_held_until_it_pays() {
    let _g = test_lock();
    let _c = Clean::new();
    let _m = Masks::set(0b11, 0b01);
    let a = PhysFrame::new().expect("arena");
    let b = PhysFrame::new().expect("arena");
    let pa = a.paddr();
    let before = test_frames::live_frames();
    assert!(!remote_flush_tlb_with(
        0,
        Some(0x7000),
        None,
        Unused::FlushesLater
    ));
    assert!(reach::owes(1));
    drop(a);
    assert_eq!(test_frames::live_frames(), before, "held, not freed");
    assert_eq!(shootdown_debt_stats().2, 1);
    // CPU 1 comes up: its ready flush pays what it was owed.
    mark_cpu_ipi_ready(1);
    assert!(!reach::owes(1));
    // The next free hands back the held frame and itself.
    drop(b);
    assert_eq!(test_frames::live_frames(), before - 2);
    assert_eq!(shootdown_debt_stats().2, 0);
    // 5. Reused: the allocator hands the frame out again.
    let again: alloc::vec::Vec<PhysFrame> =
        (0..2).map(|_| PhysFrame::new().expect("arena")).collect();
    assert!(
        again.iter().any(|f| f.paddr() == pa),
        "the held frame is reusable once paid"
    );
}

// The debt of one CPU outlives a drain that predates it: a later flush that
// misses the same CPU again keeps holding.
#[test]
fn a_debt_noted_again_after_a_payment_is_not_lost() {
    let _g = test_lock();
    let _c = Clean::new();
    reach::owe_flush(0b10);
    tlb_shootdown_ack_on(1);
    assert!(!reach::owes(1));
    reach::owe_flush(0b10);
    assert!(reach::owes(1));
    let f = PhysFrame::new().expect("arena");
    let before = test_frames::live_frames();
    drop(f);
    assert_eq!(test_frames::live_frames(), before);
    tlb_shootdown_ack_on(1);
    reach::release_held_frames(|p| crate::KHANDLER.frame_dealloc(p));
    assert_eq!(test_frames::live_frames(), before - 1);
}

// 6. A CPU no IPI can address does not come online (it parks itself).
#[test]
fn a_cpu_no_ipi_can_address_is_not_admitted() {
    let _g = test_lock();
    let _c = Clean::new();
    let _m = Masks::set(0b1, 0b1);
    reach::FAIL_SEND.store(0b100, Ordering::SeqCst);
    assert!(!admit_online(2));
    assert_eq!(cpu_online_mask(), 0b1);
    assert!(!admit_online(MAX_CORE_NUM));
    reach::FAIL_SEND.store(0, Ordering::SeqCst);
    assert!(admit_online(2));
    assert_eq!(cpu_online_mask(), 0b101);
}

// 7. Page-table pages freed after a flush that missed a CPU (what
//    `release_page_tables` drops) are held like any frame -- even with the
//    table-freeing flush, which interrupts idle CPUs too.
#[test]
fn page_tables_freed_while_a_cpu_owes_the_flush_are_held() {
    let _g = test_lock();
    let _c = Clean::new();
    let _m = Masks::set(0b111, 0b011);
    let tables: alloc::vec::Vec<PhysFrame> = (0..3)
        .map(|_| PhysFrame::new_zero().expect("arena"))
        .collect();
    let before = test_frames::live_frames();
    let reached = flush_while(
        |_| tlb_shootdown_ack_on(1),
        Some(0x11_000),
        Unused::Interrupted,
    );
    assert!(!reached, "cpu 2 is online and not taking IPIs");
    drop(tables);
    assert_eq!(
        test_frames::live_frames(),
        before,
        "no table back before cpu 2 flushes"
    );
    mark_cpu_ipi_ready(2);
    reach::release_held_frames(|p| crate::KHANDLER.frame_dealloc(p));
    assert_eq!(test_frames::live_frames(), before - 3);
}

// A corrupt `cpu_id()` on the initiator: every online CPU owes the flush.
#[test]
fn an_initiator_with_a_corrupt_id_leaves_every_cpu_owing() {
    let _g = test_lock();
    let _c = Clean::new();
    let _m = Masks::set(0b11, 0b11);
    reach::flush_with_unknown_self();
    assert!(reach::owes(0) && reach::owes(1));
    tlb_shootdown_ack_on(0);
    tlb_shootdown_ack_on(1);
    assert!(!reach::owes(0) && !reach::owes(1));
}
