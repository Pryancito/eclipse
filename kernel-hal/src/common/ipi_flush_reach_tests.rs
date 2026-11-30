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
