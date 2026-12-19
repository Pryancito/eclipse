//! What a TLB shootdown does about a CPU it could not reach (audit
//! VM/TLB-001), kept apart from `ipi.rs` for the file-size ceiling.
//!
//! The contract: **when a shootdown returns, every CPU that may hold the old
//! translation has invalidated it after the request, or the memory it covered
//! cannot go back to the frame allocator until it has.** A boolean the callers
//! drop is not that contract -- more than fifteen paths free frames or page
//! tables after a flush, and every one of them used to discard it. So the
//! guarantee is given here, below all of them:
//!
//! 1. **A CPU joins the online set only if an IPI can be addressed to it**
//!    ([`admit_online`]). One that cannot parks itself with interrupts
//!    masked before it has run a thread, which is the only moment a CPU can be
//!    retired with an architectural guarantee: it does it itself, holding no
//!    user translation.
//! 2. **A CPU that is servicing IPIs is never dropped from a shootdown.** If
//!    its IPI cannot be sent ([`send_tlb_ipi`] fails), the full flush it owes
//!    is noted on its overflow counter ([`owe_unsent`]) and the initiator
//!    keeps waiting: the CPU's own timer tick drains the debt
//!    (`timer_tick` -> `tlb_shootdown_pump`) within one tick. A send that
//!    fails turns from "skipped, its TLB may be stale" into "slow".
//! 3. **What still cannot be confirmed is held, not freed.** Two exits are
//!    left that no IPI can close: a CPU online but not yet servicing IPIs
//!    (bring-up), and a corrupt `cpu_id()` on the initiator. For those the
//!    flush is owed on each missed CPU's overflow counter ([`owe_flush`]) and,
//!    until every one has paid, a freed [`PhysFrame`](crate::mem::PhysFrame) goes
//!    to a holding list instead of the allocator ([`hold_freed_frame`]). It
//!    over-holds -- an unrelated frame freed in the same window waits too --
//!    which delays memory and never exposes it. A permission downgrade (COW,
//!    `mprotect`, the write-protect of `fork`) frees nothing and so is not
//!    covered by holding: that is why (1) and (2) carry the weight and (3)
//!    is the second line.
//!
//! The ordinary path pays one relaxed load in `PhysFrame::drop` and one queue
//! peek per timer tick.

use super::*;
use crate::PhysAddr;
use core::sync::atomic::AtomicUsize;

// ── 1. admission ────────────────────────────────────────────────────────────

/// Join the online set if an IPI can reach `cpu`, and say whether it did.
///
/// Called by each secondary CPU at the end of its bring-up, in place of
/// [`mark_cpu_online`]. `false` means the CPU must park itself with
/// interrupts masked and never run a thread: every shootdown would have to
/// reach it, and none can. The architecture's own sender is asked
/// (`ipi_addressable`), the same resolution `send_ipi` makes, so the two
/// cannot disagree.
pub fn admit_online(cpu: usize) -> bool {
    let addressable = ipi_queue(cpu).is_some() && crate::interrupt::ipi_addressable(cpu);
    if cpu >= MAX_CORE_NUM || !addressable || (cfg!(test) && send_fails(cpu)) {
        crate::klog_warn!(
            "[smp] cpu {} cannot be sent an IPI: parked, it will not run (no TLB shootdown could reach it)",
            cpu
        );
        return false;
    }
    mark_cpu_online(cpu);
    true
}

// ── 2. a send that fails ────────────────────────────────────────────────────

/// Fault injection: CPUs whose shootdown IPI "cannot be sent" (the boot
/// option `IPIFAIL=<mask>`, and the tests). Zero on every ordinary boot.
pub(super) static FAIL_SEND: AtomicU64 = AtomicU64::new(0);

/// Make every shootdown IPI to the CPUs in `mask` fail as an unaddressable
/// one would, so the path that waits for their tick can be driven on a real
/// boot (`IPIFAIL=<mask>`). Their wake kicks still arrive.
pub fn set_ipi_fail_mask(mask: u64) {
    FAIL_SEND.store(mask, Ordering::SeqCst);
}

fn send_fails(cpu: usize) -> bool {
    cpu < MAX_CORE_NUM && FAIL_SEND.load(Ordering::Relaxed) & (1u64 << cpu) != 0
}

/// Send a shootdown IPI; `false` when the sender could not address it.
pub(super) fn send_tlb_ipi(cpu: usize, reason: IpiEntry) -> bool {
    if send_fails(cpu) {
        return false;
    }
    crate::interrupt::send_ipi(cpu, reason).is_ok()
}

/// A target whose IPI could not be sent: note the full flush it owes and give
/// back the overflow generation its acknowledgement must reach. It drains the
/// debt from its own timer tick (or any other drain), so the initiator waits
/// for it like for any target instead of dropping it.
pub(super) fn owe_unsent(cpu: usize) -> u64 {
    note_ipi_queue_overflow(cpu);
    UNSENT.fetch_add(1, Ordering::Relaxed);
    IPI_OVERFLOW_GEN[cpu].load(Ordering::SeqCst)
}

/// Shootdown IPIs that could not be sent (each one waited for the target's
/// tick instead).
static UNSENT: AtomicU64 = AtomicU64::new(0);

// ── the entry point ─────────────────────────────────────────────────────────

/// [`remote_flush_tlb_on`], saying what becomes of a CPU with no thread.
///
/// Returns whether every online CPU other than `me` either acknowledged the
/// flush or was left out on purpose (filtered by `aspace`, or deferred by lazy
/// TLB): `false` when one is online but not yet [`IPI_READY`], or `me` is not
/// the online CPU. Each such CPU owes the flush and frames are held until it
/// pays (this module). See [`remote_flush_tlb_kernel_reached_all`].
pub(crate) fn remote_flush_tlb_with(
    me: usize,
    va: Option<usize>,
    aspace: Option<usize>,
    unused: Unused,
) -> bool {
    let missed = flush_and_wait(me, va, aspace, unused);
    owe_flush(missed);
    missed == 0
}

// ── 3. what no IPI can confirm ──────────────────────────────────────────────

/// CPUs that owe a flush nobody could ask them for, and the overflow
/// generation each one's acknowledgement must reach. A bit is set only after
/// its goal, and cleared only by [`settled`], which re-reads the goal after
/// clearing: a debt noted in between is never lost.
static DEBT_MASK: AtomicU64 = AtomicU64::new(0);
#[allow(clippy::declare_interior_mutable_const)]
const ZERO_GOAL: AtomicU64 = AtomicU64::new(0);
static DEBT_GOAL: [AtomicU64; MAX_CORE_NUM] = [ZERO_GOAL; MAX_CORE_NUM];

/// Flushes that returned with a CPU missed (each one noted a debt).
static OWED: AtomicU64 = AtomicU64::new(0);

/// The test that noted the debt: under `cargo test` every test shares these
/// statics, and a debt one test leaves must not hold another test's frames.
#[cfg(test)]
static DEBT_OWNER: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
fn who() -> u64 {
    std::thread::current().id().as_u64().get()
}
#[cfg(test)]
std::thread_local! {
    /// Only a test that asks for it notes debts: the online/ready masks are
    /// shared too, and another test's flush seeing them half set by an IPI
    /// test must not start holding that test's frames.
    pub(super) static DEBT_ARMED: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// `missed` are CPUs a flush that just changed or removed a mapping did not
/// reach. Each owes a full flush, and frames freed from now on are held until
/// all have made it.
pub(super) fn owe_flush(missed: u64) {
    let valid = if MAX_CORE_NUM >= 64 {
        u64::MAX
    } else {
        (1u64 << MAX_CORE_NUM) - 1
    };
    let missed = missed & valid;
    if missed == 0 {
        return;
    }
    #[cfg(test)]
    if !DEBT_ARMED.with(|armed| armed.get()) {
        return;
    }
    OWED.fetch_add(1, Ordering::Relaxed);
    #[cfg(test)]
    DEBT_OWNER.store(who(), Ordering::SeqCst);
    for_each_cpu(missed, |cpu| {
        note_ipi_queue_overflow(cpu);
        let goal = IPI_OVERFLOW_GEN[cpu].load(Ordering::SeqCst);
        DEBT_GOAL[cpu].fetch_max(goal, Ordering::SeqCst);
        DEBT_MASK.fetch_or(1u64 << cpu, Ordering::SeqCst);
    });
}

/// The initiator's `cpu_id()` names no CPU: flush here, and owe the flush on
/// every online CPU, since which one we are is exactly what is unknown.
pub(super) fn flush_with_unknown_self() {
    crate::vm::flush_tlb(None);
    owe_flush(cpu_online_mask());
}

/// Whether every debt is paid, clearing the bits of those that are.
fn settled() -> bool {
    let mask = DEBT_MASK.load(Ordering::SeqCst);
    for_each_cpu(mask, |cpu| {
        let paid = |cpu: usize| {
            IPI_OVERFLOW_ACK[cpu].load(Ordering::SeqCst) >= DEBT_GOAL[cpu].load(Ordering::SeqCst)
        };
        if paid(cpu) {
            DEBT_MASK.fetch_and(!(1u64 << cpu), Ordering::SeqCst);
            // A debt noted between the check and the clear raised the goal
            // before setting the bit again; put the bit back for it.
            if !paid(cpu) {
                DEBT_MASK.fetch_or(1u64 << cpu, Ordering::SeqCst);
            }
        }
    });
    DEBT_MASK.load(Ordering::SeqCst) == 0
}

/// Frames held at once. Past it a frame is never freed (counted in `lost`):
/// leaking a page is safe, handing it to a new owner while a CPU may still
/// write it through an old translation is not.
const HOLD_SLOTS: usize = 8192;

struct Held {
    frames: [PhysAddr; HOLD_SLOTS],
    len: usize,
}

static HELD: crate::sync::Mutex<Held> = crate::sync::Mutex::new(Held {
    frames: [0; HOLD_SLOTS],
    len: 0,
});
static HELD_NOW: AtomicUsize = AtomicUsize::new(0);
static RELEASED: AtomicU64 = AtomicU64::new(0);
static LOST: AtomicU64 = AtomicU64::new(0);

/// Called by `PhysFrame::drop` before the frame goes back to the allocator:
/// `true` when a flush debt is outstanding and the frame was held (or, with
/// the list full, kept out for good) instead.
pub fn hold_freed_frame(paddr: PhysAddr) -> bool {
    if DEBT_MASK.load(Ordering::Acquire) == 0 {
        return false;
    }
    #[cfg(test)]
    if DEBT_OWNER.load(Ordering::SeqCst) != who() {
        return false;
    }
    // Under the lock, so a release that found the debts paid cannot run
    // between this check and the insert and free a frame held for a newer one.
    let mut held = HELD.lock();
    if settled() {
        return false;
    }
    if held.len == HOLD_SLOTS {
        LOST.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    let at = held.len;
    held.frames[at] = paddr;
    held.len += 1;
    HELD_NOW.store(held.len, Ordering::Release);
    true
}

/// Hand every held frame to `free` once no debt is outstanding. Frees outside
/// the lock, in batches, so the allocator's locks are never taken under it.
pub fn release_held_frames(mut free: impl FnMut(PhysAddr)) {
    if HELD_NOW.load(Ordering::Acquire) == 0 {
        return;
    }
    loop {
        let mut batch = [0 as PhysAddr; 32];
        let n = {
            let mut held = HELD.lock();
            if held.len == 0 || !settled() {
                return;
            }
            let n = held.len.min(batch.len());
            let from = held.len - n;
            batch[..n].copy_from_slice(&held.frames[from..held.len]);
            held.len = from;
            HELD_NOW.store(held.len, Ordering::Release);
            n
        };
        RELEASED.fetch_add(n as u64, Ordering::Relaxed);
        batch[..n].iter().for_each(|&p| free(p));
    }
}

/// `(sends that failed, flushes that missed a CPU, frames held now, frames
/// released, frames kept out for good)` since boot, for `/proc/perf/kernel`.
pub fn shootdown_debt_stats() -> (u64, u64, usize, u64, u64) {
    (
        UNSENT.load(Ordering::Relaxed),
        OWED.load(Ordering::Relaxed),
        HELD_NOW.load(Ordering::Relaxed),
        RELEASED.load(Ordering::Relaxed),
        LOST.load(Ordering::Relaxed),
    )
}

/// Forget every debt and held frame (tests only: the statics outlive a test).
#[cfg(test)]
pub(super) fn reset_debt() {
    DEBT_MASK.store(0, Ordering::SeqCst);
    for goal in DEBT_GOAL.iter() {
        goal.store(0, Ordering::SeqCst);
    }
    let mut held = HELD.lock();
    held.len = 0;
    HELD_NOW.store(0, Ordering::SeqCst);
}

/// Whether CPU `cpu` owes a debt nobody could ask it for (tests).
#[cfg(test)]
pub(super) fn owes(cpu: usize) -> bool {
    !settled() && DEBT_MASK.load(Ordering::SeqCst) & (1u64 << cpu) != 0
}
