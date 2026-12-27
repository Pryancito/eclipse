//! The fence interrupt's service routine, run on a BAR0 made of plain memory.
//!
//! `FenceIrq::fired` is the whole of what the MSI does on the driver's
//! interrupt thread, and it had never run outside a GPU: every number it
//! reads and writes is a register offset the RM hands over at arming time.
//! Here those offsets point into a buffer, so what the routine wrote (the
//! write-one-to-clear of a leaf, the top-level retrigger, the MSI re-arm) and
//! what it left alone can be read back.

use super::*;
use crate::utils::dma_provider::test_clock;

/// Register offsets of the fake BAR0, in bytes.
const LEAF0: u32 = 0x00;
const LEAF0_EN: u32 = 0x04;
const LEAF1: u32 = 0x08;
const LEAF1_EN: u32 = 0x0c;
const TOP_EN_SET: u32 = 0x40;
const TOP_EN_CLEAR: u32 = 0x44;
const MSI_REARM: u32 = 0x50;
const TOP_MASK: u32 = 0x5;

/// What a register holds before the routine runs: anything it does not
/// write keeps this.
const UNTOUCHED: u32 = 0xdead_beef;

/// A BAR0 of 64 registers, every one [`UNTOUCHED`].
struct FakeBar0(alloc::boxed::Box<[u32; 64]>);

impl FakeBar0 {
    fn new() -> Self {
        FakeBar0(alloc::boxed::Box::new([UNTOUCHED; 64]))
    }
    fn base(&self) -> usize {
        self.0.as_ptr() as usize
    }
    fn get(&self, off: u32) -> u32 {
        // SAFETY: inside the buffer; volatile because the routine wrote it
        // through a raw pointer.
        unsafe { core::ptr::read_volatile(self.0.as_ptr().add(off as usize / 4)) }
    }
    fn set(&mut self, off: u32, v: u32) {
        self.0[off as usize / 4] = v;
    }
}

fn layout(leaf_count: u32, msi_kind: u32) -> FenceIrqLayout {
    let mut l = FenceIrqLayout::default();
    l.top_mask[0] = TOP_MASK;
    l.top_en_set[0] = TOP_EN_SET;
    l.top_en_clear[0] = TOP_EN_CLEAR;
    l.leaf_count = leaf_count;
    l.leaf_idx[0] = 3;
    l.leaf_idx[1] = 4;
    l.leaf_reg[0] = LEAF0;
    l.leaf_en_set_reg[0] = LEAF0_EN;
    l.leaf_reg[1] = LEAF1;
    l.leaf_en_set_reg[1] = LEAF1_EN;
    l.msi_rearm_reg = MSI_REARM;
    l.msi_kind = msi_kind;
    l.gsp_vector = u32::MAX;
    l
}

fn irq_on(bar0: &FakeBar0, layout: FenceIrqLayout) -> FenceIrq {
    FenceIrq {
        bar0: bar0.base(),
        vector: 7,
        instance: 1,
        layout,
        emit: Arc::new(AtomicBool::new(true)),
        off: AtomicBool::new(false),
        fired: AtomicU64::new(0),
        cleared: AtomicU64::new(0),
        window_start_us: AtomicU64::new(0),
        window_count: AtomicU32::new(0),
    }
}

/// Puts the kernel's interrupt state back however the test ends: giving the
/// interrupt up vetoes it for the whole binary.
struct Reset;
impl Drop for Reset {
    fn drop(&mut self) {
        crate::scheme::syncobj::fence_irq_reset_for_test();
    }
}

#[test]
fn an_interrupt_clears_only_the_pending_enabled_bits_and_rearms_the_tree() {
    let _reset = Reset;
    let mut bar0 = FakeBar0::new();
    // Leaf 0: bits 0, 1 and 3 latched, only 0 and 1 enabled.
    bar0.set(LEAF0, 0b1011);
    bar0.set(LEAF0_EN, 0b0011);
    // Leaf 1: a bit latched that is not enabled.
    bar0.set(LEAF1, 0b0100);
    bar0.set(LEAF1_EN, 0);
    let irq = irq_on(&bar0, layout(2, 1));
    let gen = crate::scheme::syncobj::fence_irq_gen();

    irq.fired();

    assert_eq!(
        bar0.get(LEAF0),
        0b0011,
        "write-one-to-clear of exactly the pending, enabled bits"
    );
    assert_eq!(
        bar0.get(LEAF1),
        0b0100,
        "a leaf with nothing enabled pending is not written"
    );
    assert_eq!(bar0.get(TOP_EN_CLEAR), TOP_MASK, "top enable cleared");
    assert_eq!(bar0.get(TOP_EN_SET), TOP_MASK, "and set again");
    assert_eq!(bar0.get(MSI_REARM), 0, "the MSI is re-armed");
    assert_eq!(irq.fired.load(Ordering::Relaxed), 1);
    assert_eq!(irq.cleared.load(Ordering::Relaxed), 1);
    assert!(
        crate::scheme::syncobj::fence_irq_gen() > gen,
        "the kernel's waiters were told"
    );
    assert!(!irq.off.load(Ordering::Relaxed));
}

#[test]
fn an_interrupt_with_nothing_pending_still_rearms_and_wakes_but_clears_nothing() {
    let _reset = Reset;
    let mut bar0 = FakeBar0::new();
    bar0.set(LEAF0, 0b1);
    bar0.set(LEAF0_EN, 0);
    let irq = irq_on(&bar0, layout(1, 1));
    let gen = crate::scheme::syncobj::fence_irq_gen();

    irq.fired();

    assert_eq!(bar0.get(LEAF0), 0b1, "no clear without a pending bit");
    assert_eq!(bar0.get(TOP_EN_SET), TOP_MASK);
    assert_eq!(irq.fired.load(Ordering::Relaxed), 1);
    assert_eq!(irq.cleared.load(Ordering::Relaxed), 0);
    assert!(crate::scheme::syncobj::fence_irq_gen() > gen);
}

#[test]
fn a_layout_without_an_msi_rearm_register_writes_none() {
    let _reset = Reset;
    let mut bar0 = FakeBar0::new();
    bar0.set(LEAF0, 0);
    bar0.set(LEAF0_EN, 0);
    let mut l = layout(1, 1);
    l.msi_rearm_reg = 0;
    // Register 0 is LEAF0: a rearm written there would show.
    let irq = irq_on(&bar0, l);
    irq.fired();
    assert_eq!(bar0.get(LEAF0), 0);
    assert_eq!(bar0.get(MSI_REARM), UNTOUCHED);
}

#[test]
fn a_gpu_that_reads_all_ones_gives_the_interrupt_up_for_good() {
    let _reset = Reset;
    let mut bar0 = FakeBar0::new();
    bar0.set(LEAF0, u32::MAX);
    bar0.set(LEAF0_EN, u32::MAX);
    let irq = irq_on(&bar0, layout(1, 1));

    irq.fired();

    assert!(irq.off.load(Ordering::Relaxed), "given up");
    assert!(
        !irq.emit.load(Ordering::Relaxed),
        "the ring no longer asks for the interrupt"
    );
    assert_eq!(
        bar0.get(TOP_EN_CLEAR),
        TOP_MASK,
        "the subtree is turned off at the top"
    );
    assert_eq!(bar0.get(TOP_EN_SET), UNTOUCHED, "and not turned on again");
    assert_eq!(bar0.get(MSI_REARM), UNTOUCHED, "nor the MSI re-armed");
    assert_eq!(bar0.get(LEAF0), u32::MAX, "nothing was cleared");
    assert!(
        crate::scheme::syncobj::fence_irq_vetoed_for_test(),
        "the kernel's waiters go back to the poll"
    );

    // An MSI after that is not served at all.
    bar0.set(TOP_EN_CLEAR, UNTOUCHED);
    irq.fired();
    assert_eq!(irq.fired.load(Ordering::Relaxed), 1);
    assert_eq!(bar0.get(TOP_EN_CLEAR), UNTOUCHED);
    assert!(irq.line().contains("GIVEN UP"));
}

#[test]
fn more_than_the_storm_limit_in_one_second_gives_the_interrupt_up() {
    let _reset = Reset;
    let mut bar0 = FakeBar0::new();
    bar0.set(LEAF0, 0);
    bar0.set(LEAF0_EN, 0);
    let irq = irq_on(&bar0, layout(1, 1));
    test_clock::set(5_000_000);
    irq.window_start_us.store(4_500_000, Ordering::Relaxed);
    irq.window_count.store(STORM_PER_SEC, Ordering::Relaxed);

    irq.fired();

    assert!(irq.off.load(Ordering::Relaxed));
    assert_eq!(
        bar0.get(TOP_EN_SET),
        UNTOUCHED,
        "a storm is not served, only stopped"
    );
    test_clock::set(0);
}

#[test]
fn the_storm_count_starts_again_every_second() {
    let _reset = Reset;
    let mut bar0 = FakeBar0::new();
    bar0.set(LEAF0, 0);
    bar0.set(LEAF0_EN, 0);
    let irq = irq_on(&bar0, layout(1, 1));
    // A full window, but it began more than a second ago.
    test_clock::set(6_000_000);
    irq.window_start_us.store(4_000_000, Ordering::Relaxed);
    irq.window_count.store(STORM_PER_SEC, Ordering::Relaxed);

    irq.fired();

    assert!(
        !irq.off.load(Ordering::Relaxed),
        "a new window, not a storm"
    );
    assert_eq!(irq.window_start_us.load(Ordering::Relaxed), 6_000_000);
    assert_eq!(irq.window_count.load(Ordering::Relaxed), 1);
    assert_eq!(bar0.get(TOP_EN_SET), TOP_MASK);
    test_clock::set(0);
}

#[test]
fn a_leaf_count_past_the_layout_is_capped_to_the_leaves_it_has() {
    let _reset = Reset;
    let mut bar0 = FakeBar0::new();
    // Every leaf past the two above points at register 0 (LEAF0).
    bar0.set(LEAF0, 0);
    bar0.set(LEAF0_EN, 0);
    bar0.set(LEAF1, 0);
    bar0.set(LEAF1_EN, 0);
    let irq = irq_on(&bar0, layout(1000, 1));
    irq.fired();
    assert!(!irq.off.load(Ordering::Relaxed));
    assert_eq!(irq.fired.load(Ordering::Relaxed), 1);
}

#[test]
fn the_gpudbg_line_names_the_msi_kind() {
    let bar0 = FakeBar0::new();
    for (kind, name) in [(1, "msi MSI"), (2, "msi MSI-X"), (0, "msi ?"), (9, "msi ?")] {
        let irq = irq_on(&bar0, layout(1, kind));
        let line = irq.line();
        assert!(line.contains(name), "{}: {}", kind, line);
        assert!(line.contains("vector 7"), "{}", line);
        assert!(!line.contains("GIVEN UP"), "{}", line);
    }
}

#[test]
fn a_slot_says_why_it_has_no_interrupt() {
    let slot = Slot::new();
    assert!(!slot.emits());
    let was = enabled();
    set_enabled(true);
    assert!(slot.line().contains("not armed yet"), "{}", slot.line());
    set_enabled(false);
    assert!(
        slot.line().contains("nvidia.fence_irq=off"),
        "{}",
        slot.line()
    );
    set_enabled(true);
    slot.state.store(2, Ordering::Relaxed);
    assert!(slot.line().contains("not available"), "{}", slot.line());
    set_enabled(was);
}

#[test]
fn an_armed_slot_reports_its_interrupt() {
    let bar0 = FakeBar0::new();
    let slot = Slot::new();
    *slot.irq.lock() = Some(Arc::new(irq_on(&bar0, layout(1, 2))));
    assert!(slot.line().contains("MSI-X"), "{}", slot.line());
}

#[test]
fn the_notify_words_are_non_stall_interrupt_zero_on_subchannel_zero() {
    // `NVC46F_NON_STALL_INTERRUPT` (0x20) is method 8; one data word, 0.
    assert_eq!(notify_words(), [0x2001_0008, 0]);
}

#[test]
fn a_fence_slot_gets_the_notify_words_only_with_the_interrupt_on_and_room_for_them() {
    let gpu = NvidiaGpu::for_test(0x1F06, 8192);
    let mut ring = [UNTOUCHED; 8];
    let va = ring.as_mut_ptr() as usize;

    // Interrupt off: the slot is left as it was.
    assert_eq!(gpu.fence_notify(va, 4, 32), 4);
    assert_eq!(ring[4], UNTOUCHED);

    gpu.fence_irq.emit.store(true, Ordering::Release);
    // Four words of release in an 8-word slot: room for two more.
    assert_eq!(gpu.fence_notify(va, 4, 32), 6);
    assert_eq!(&ring[4..6], &notify_words());
    assert_eq!(ring[6], UNTOUCHED, "nothing past the two words");

    // Seven words of release: no room, the slot keeps seven.
    let mut ring = [UNTOUCHED; 8];
    let va = ring.as_mut_ptr() as usize;
    assert_eq!(gpu.fence_notify(va, 7, 32), 7);
    assert_eq!(ring[7], UNTOUCHED);
    // Exactly enough room.
    assert_eq!(gpu.fence_notify(va, 6, 32), 8);
    assert_eq!(&ring[6..8], &notify_words());
}

#[test]
fn the_kernels_own_driver_never_arms_the_interrupt() {
    // Only the driver in a process (`udrv-nvidia`) has an interrupt thread
    // to serve the MSI on; the kernel's build keeps polling.
    let gpu = NvidiaGpu::for_test(0x1F06, 8192);
    let was = enabled();
    set_enabled(true);
    assert_eq!(gpu.arm_fence_irq(0, 42u32), Some(42));
    assert_eq!(gpu.fence_irq.state.load(Ordering::Relaxed), 0);
    assert!(!gpu.fence_irq.emits());
    assert!(gpu.fence_irq.irq.lock().is_none());
    set_enabled(was);
}
