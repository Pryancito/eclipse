//! `cpu_id_bounds_tests`, moved out of `ipi.rs` to keep it under the
//! file-size ceiling (`cargo test -p xtask tamano`).

use super::*;

/// `lock::current_cpu_id()`'s answer for a CPU that never got a dense
/// logical id. It arrives here through `cpu_id()` like any other.
const NO_CPU: usize = 255;

/// Restore whichever masks a test disturbs.
struct Masks {
    online: u64,
    ready: u64,
}

impl Masks {
    fn empty() -> Self {
        let me = Masks {
            online: CPU_ONLINE.load(Ordering::SeqCst),
            ready: IPI_READY.load(Ordering::SeqCst),
        };
        CPU_ONLINE.store(0, Ordering::SeqCst);
        IPI_READY.store(0, Ordering::SeqCst);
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
fn a_cpu_with_no_slot_is_never_marked_online() {
    let _g = test_lock();
    // `cpu_online_mask` is what `can_receive_ipi` gates on and what the
    // bring-up counts; a bit for a cpu with no per-CPU row is a target
    // nothing can look up.
    let _m = Masks::empty();
    mark_cpu_online(MAX_CORE_NUM);
    mark_cpu_online(NO_CPU);
    mark_cpu_online(usize::MAX);
    assert_eq!(cpu_online_mask(), 0);
}

#[test]
fn a_cpu_with_no_slot_is_never_marked_ready_for_shootdowns() {
    let _g = test_lock();
    // This is the mask `remote_flush_tlb_on` turns straight into
    // `targets`, and every target is indexed into `SHOOTDOWN_GOAL[me][..]`
    // with no bound of its own.
    let _m = Masks::empty();
    mark_cpu_ipi_ready(MAX_CORE_NUM);
    mark_cpu_ipi_ready(NO_CPU);
    mark_cpu_ipi_ready(usize::MAX);
    assert_eq!(IPI_READY.load(Ordering::SeqCst), 0);
}

#[test]
fn an_overflow_noted_for_a_cpu_with_no_slot_indexes_nothing() {
    let _g = test_lock();
    // The sharpest of the three: the guard admitted the id and the very
    // next line indexed `IPI_OVERFLOW_GEN[cpuid]`, from the IPI publish
    // path — interrupt context, locks held.
    let _m = Masks::empty();
    let before: alloc::vec::Vec<u64> = (0..MAX_CORE_NUM)
        .map(|c| IPI_OVERFLOW_GEN[c].load(Ordering::SeqCst))
        .collect();
    note_ipi_queue_overflow(MAX_CORE_NUM);
    note_ipi_queue_overflow(NO_CPU);
    note_ipi_queue_overflow(usize::MAX);
    for cpu in 0..MAX_CORE_NUM {
        assert_eq!(
            IPI_OVERFLOW_GEN[cpu].load(Ordering::SeqCst),
            before[cpu],
            "cpu {} has no business being touched by those ids",
            cpu
        );
    }
    // And the demand is still read through the same guard.
    assert!(!overflow_pending(MAX_CORE_NUM));
    assert!(!overflow_pending(NO_CPU));
    assert!(!overflow_pending(usize::MAX));
}

#[test]
fn the_guards_admit_every_cpu_that_has_a_row_and_the_masks_can_name_them_all() {
    let _g = test_lock();
    // The other half of the three tests above: they show that an id with no
    // row is refused; this shows that no id WITH a row is. A guard written
    // one short (`cpu + 1 < MAX_CORE_NUM`) would leave the last CPU never
    // online and never targeted by a shootdown, with every test above still
    // green. (The old form of this test asserted `cpu < MAX_CORE_NUM` for the
    // bits of a `u64` with MAX_CORE_NUM == 64, which nothing could fail.)
    //
    // And the shapes have to agree the other way too: a table longer than the
    // 64 bits of the masks would hold CPUs no shootdown could ever target.
    const {
        assert!(
            MAX_CORE_NUM <= 64,
            "MAX_CORE_NUM is wider than the u64 CPU masks"
        )
    };
    let every = if MAX_CORE_NUM == 64 {
        u64::MAX
    } else {
        (1u64 << MAX_CORE_NUM) - 1
    };
    let _m = Masks::empty();
    for cpu in 0..MAX_CORE_NUM {
        mark_cpu_online(cpu);
        mark_cpu_ipi_ready(cpu);
    }
    assert_eq!(
        cpu_online_mask(),
        every,
        "a cpu with a row was not let online"
    );
    assert_eq!(
        IPI_READY.load(Ordering::SeqCst),
        every,
        "a cpu with a row was not let take shootdowns"
    );
}

#[test]
fn a_cpu_with_no_slot_is_never_worth_kicking_even_if_a_mask_names_it() {
    let _g = test_lock();
    // Belt and braces: `wake_kick_wanted` bounds the id itself, so an
    // online mask corrupted into naming a cpu past the tables stops here.
    let _m = Masks::empty();
    CPU_ONLINE.store(u64::MAX, Ordering::SeqCst);
    assert!(!wake_kick_wanted(MAX_CORE_NUM));
    assert!(!wake_kick_wanted(NO_CPU));
    assert!(!wake_kick_wanted(usize::MAX));
}
