//! The dense logical CPU id registry, shared by every architecture's SMP
//! bring-up.
//!
//! Hardware CPU identifiers are sparse: Local APIC ids leave gaps between
//! cores, threads and sockets (and are 32-bit wide in x2APIC mode), riscv hart
//! ids skip the harts a board reserves, and an MPIDR affinity repeats its Aff0
//! field in every cluster. None of them can index a per-CPU array, so each CPU
//! is handed a *dense logical id* (0..`MAX_CORE_NUM`, the boot CPU always 0)
//! the moment SMP bring-up reaches it, and everything above this layer — the
//! IPI queues, the per-CPU blocks, `cpu_online_mask`, the lock crate's
//! per-CPU depth counters — is indexed by that id alone.
//!
//! Each architecture used to keep its own copy of this bookkeeping and they
//! had drifted, in the direction that costs a machine rather than a core:
//!
//!  * **x86_64** kept a `LOGICAL_REGISTERED` bitmask beside its
//!    `logical -> apic` table, precisely so an id nobody had wired resolved to
//!    `None` rather than to APIC 0. Its own doc comment says why: falling back
//!    to 0 would aim another CPU's IPI at the BSP. **riscv and aarch64 had no
//!    such mask**, and their tables start at zero, so
//!    `logical_to_hart(never_registered)` was the boot hart and
//!    `logical_to_affinity(never_registered)` was the boot CPU — while the
//!    shootdown initiator waited for an acknowledgement from a CPU that was
//!    never signalled, which is the wait with no timeout in
//!    [`remote_flush_tlb_on`](super::ipi::remote_flush_tlb_on).
//!  * **x86_64** asserted that the ids it hands out fit the tables; riscv and
//!    aarch64 counted in an `AtomicU8` and stored through a `.get()` that
//!    silently dropped anything past the end — so CPU 64 got an id that
//!    passes every `< MAX_CORE_NUM` check *nowhere*, no reverse-map entry, and
//!    a `lock` forward-map entry pointing at a per-CPU slot it shares with
//!    somebody else.
//!  * **x86_64** could give an id back when the AP it was meant for turned out
//!    not to be startable. Nothing else could, and x86_64 only did it on one
//!    of the two paths that need it (see `unregister` below).
//!
//! One registry, one set of rules, and the rules are testable on the host —
//! which matters here more than usual, because none of this code runs in CI:
//! the emulator boots one or two cores and the bring-up paths that use it are
//! `target_os = "none"` to a CPU.

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::config::MAX_CORE_NUM;

/// The `registered` bitmask is a `u64`, so it can only name 64 CPUs. Every
/// guard in this module is spelled `< MAX_CORE_NUM` rather than `< 64` so the
/// day that limit moves there is exactly one thing to widen, and this is it.
const _: () = assert!(
    MAX_CORE_NUM <= 64,
    "the registered mask is a u64: widen it before raising MAX_CORE_NUM past 64"
);

/// The dense logical id ↔ hardware id map for one machine.
///
/// A hardware id is whatever the architecture uses to address a CPU: a Local
/// APIC id on x86_64, a hart id on riscv, a packed MPIDR affinity on aarch64.
/// It is kept as a `u32` because an x2APIC id is that wide — truncating it to
/// a byte aliases two CPUs onto one entry and sends everything addressed to
/// one of them, TLB shootdowns included, to the other.
pub struct CpuTopology {
    /// Dense logical ids handed out so far, i.e. the next id to hand out.
    count: AtomicUsize,
    /// Which logical ids are actually wired. Needed as a separate bit because
    /// hardware id 0 is a perfectly good boot-CPU id, so 0 in the table below
    /// cannot mean "unset".
    registered: AtomicU64,
    /// logical id -> hardware id. Meaningful only where `registered` says so.
    hw_of_logical: [AtomicU32; MAX_CORE_NUM],
    /// How many low bits of a hardware id name the thread *within* a core,
    /// or [`SMT_SHIFT_UNKNOWN`] until bring-up works it out.
    ///
    /// On x86_64 this is CPUID leaf 0x0B subleaf 0's `EAX[4:0]`: shifting an
    /// APIC id right by it yields the id of the physical core the thread sits
    /// on. riscv harts and aarch64 MPIDRs have no such field, so it stays
    /// zero there and [`siblings_mask`](Self::siblings_mask) answers "no
    /// siblings", which is the truth on those machines.
    smt_shift: AtomicU32,
}

/// `smt_shift` before anybody has measured it. Distinct from a shift of 0
/// ("measured, and there is one thread per core"), because the two want
/// different behaviour the day a caller wants to warn about the first.
pub const SMT_SHIFT_UNKNOWN: u32 = u32::MAX;

impl Default for CpuTopology {
    fn default() -> Self {
        Self::new()
    }
}

impl CpuTopology {
    pub const fn new() -> Self {
        Self {
            count: AtomicUsize::new(0),
            registered: AtomicU64::new(0),
            hw_of_logical: [const { AtomicU32::new(0) }; MAX_CORE_NUM],
            smt_shift: AtomicU32::new(SMT_SHIFT_UNKNOWN),
        }
    }

    /// Record how many low bits of a hardware id name the thread within its
    /// core. Anything from 32 up is refused and left unknown: a shift that
    /// wide moves every bit out of a `u32` hardware id, so every CPU would
    /// come back as core 0 and the whole machine would look like one core's
    /// worth of SMT siblings.
    pub fn set_smt_shift(&self, shift: u32) -> bool {
        if shift >= u32::BITS {
            return false;
        }
        self.smt_shift.store(shift, Ordering::Release);
        true
    }

    /// The shift [`set_smt_shift`](Self::set_smt_shift) recorded, or
    /// [`SMT_SHIFT_UNKNOWN`].
    pub fn smt_shift(&self) -> u32 {
        self.smt_shift.load(Ordering::Acquire)
    }

    /// The other logical CPUs that share a physical core with `logical`:
    /// the registered ones whose hardware id agrees with this one's above
    /// [`smt_shift`](Self::smt_shift) bits. `logical` itself is never in the
    /// mask.
    ///
    /// Zero when the shift is unknown or zero, when `logical` is not wired,
    /// or simply when the core has one thread. A caller reading zero must
    /// treat it as "nothing known about this CPU's siblings" and behave as it
    /// did before siblings existed — not as "this core is definitely alone",
    /// because an unmeasured machine answers zero for every CPU.
    pub fn siblings_mask(&self, logical: usize) -> u64 {
        let shift = self.smt_shift.load(Ordering::Acquire);
        if shift == 0 || shift >= u32::BITS || logical >= MAX_CORE_NUM {
            return 0;
        }
        let Some(mine) = self.hw_id(logical) else {
            return 0;
        };
        let core = mine >> shift;
        let mut wired = self.registered.load(Ordering::Acquire) & !(1u64 << logical);
        let mut out = 0u64;
        while wired != 0 {
            let other = wired.trailing_zeros() as usize;
            wired &= wired - 1;
            if self.hw_of_logical[other].load(Ordering::Acquire) >> shift == core {
                out |= 1u64 << other;
            }
        }
        out
    }

    /// Hand out the next dense logical id to the CPU whose hardware id is
    /// `hw_id`, or `None` when the table is full.
    ///
    /// A CPU already registered gets back the id it already has: one hardware
    /// CPU has one logical id, and nothing outside this registry can enforce
    /// that, because nothing outside it ever sees a hardware id again. Callers
    /// that must tell "already known" from "newly handed out" -- x86_64's AP
    /// bring-up, which is about to send INIT to this id -- ask
    /// [`logical_of_hw`](Self::logical_of_hw) first.
    ///
    /// `None` rather than a panic: this runs on the BSP in the middle of AP
    /// bring-up, where the caller's answer to "one core too many" is to stop
    /// launching APs and boot with the ones it has, not to take the machine
    /// down. It must also not *consume* an id when it refuses — a plain
    /// `fetch_add` past the limit leaves `count` climbing for every CPU the
    /// firmware reports, and `count` is what userspace reads as the CPU count
    /// through `/proc/cpuinfo` and `sched_getaffinity`.
    pub fn register(&self, hw_id: u32) -> Option<usize> {
        // A hardware id this registry already holds keeps the id it already
        // has, and consumes nothing. Nothing used to stop one physical CPU
        // holding two dense ids, and the registry is the only place that can
        // tell: everything above it sees ids, not hardware.
        //
        // It is reachable on every architecture. The `acpi` crate decides
        // which MADT entry is the boot processor purely by *order* -- the
        // first Local APIC entry it reads -- and never compares it against
        // the id of the CPU actually running, so on a machine whose firmware
        // does not list the boot core first, x86_64's AP list contains the
        // BSP's own LAPIC id. Firmware that lists one core twice does the
        // same thing directly. On riscv and aarch64 each CPU registers
        // itself, so any path that reaches `register_logical_id` a second
        // time on one core is the same fault.
        //
        // What a second id costs: `count()` is what userspace reads as the
        // CPU count through `/proc/cpuinfo` and `sched_getaffinity`, so it
        // gains a core that does not exist; both ids answer `hw_id` with the
        // same hardware id, so a shootdown "broadcast" reaches that core
        // twice and its initiator waits for two acknowledgements when only
        // one CPU is there to send them -- the wait with no timeout in
        // [`remote_flush_tlb_on`](super::ipi::remote_flush_tlb_on); and the
        // second `set_logical_cpu_id` the caller makes hands `lock` a new
        // identity for a CPU that is already running under the old one.
        //
        // The scan and the claim are not one atomic step. They do not need to
        // be: two callers racing here with the *same* hardware id are two
        // callers each claiming to be the same CPU, which no bring-up path
        // does -- x86_64 registers every CPU from the BSP alone, and the
        // other two have each CPU register the one id only it can read.
        if let Some(logical) = self.logical_of_hw(hw_id) {
            return Some(logical);
        }
        let logical = self
            .count
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_CORE_NUM).then_some(n + 1)
            })
            .ok()?;
        self.hw_of_logical[logical].store(hw_id, Ordering::Release);
        self.registered.fetch_or(1u64 << logical, Ordering::Release);
        Some(logical)
    }

    /// Give back the id [`register`](Self::register) just handed out, for a CPU
    /// that turns out not to be startable — no stack for it, or it never
    /// latched the trampoline slot it was told to.
    ///
    /// Returns whether the id was still the most recent one. Only the newest
    /// id can be given back: anything else would punch a hole in the dense
    /// numbering, and dense is the whole point — the ids index `[_;
    /// MAX_CORE_NUM]` tables and are counted, not searched. The registration
    /// bit is cleared either way, so a CPU that will never run stops inviting
    /// IPIs even when its id cannot be reclaimed.
    ///
    /// Leaving an id registered is not cosmetic. It inflates the CPU count
    /// userspace sees, and it leaves a `logical -> hardware` entry that says a
    /// core which never executed an instruction is reachable — so a shootdown
    /// addressed to it is delivered into the void while its initiator waits,
    /// without a timeout, for the acknowledgement.
    pub fn unregister(&self, logical: usize) -> bool {
        if logical >= MAX_CORE_NUM {
            return false;
        }
        self.registered
            .fetch_and(!(1u64 << logical), Ordering::Release);
        self.count
            .compare_exchange(logical + 1, logical, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    }

    /// Republish `logical`'s hardware id, for a CPU that can only now read its
    /// own id authoritatively. Returns the id this replaced, when the two
    /// disagreed, so the caller can say so.
    ///
    /// x86_64 needs this and the reason generalises: the ids known before a
    /// CPU runs are provisional. The BSP seeds the map from the ACPI MADT, and
    /// the AP's first self-registration happens while its LAPIC is still in
    /// xAPIC mode — INIT leaves every AP there whatever mode the BSP is in —
    /// so it can only see the low 8 bits. If either disagrees with the truth,
    /// every IPI to this CPU is addressed to a core that does not exist.
    pub fn confirm(&self, logical: usize, hw_id: u32) -> Option<u32> {
        if logical >= MAX_CORE_NUM {
            return None;
        }
        let was_registered = self.registered.load(Ordering::Acquire) & (1u64 << logical) != 0;
        let previous = self.hw_of_logical[logical].swap(hw_id, Ordering::AcqRel);
        self.registered.fetch_or(1u64 << logical, Ordering::Release);
        (was_registered && previous != hw_id).then_some(previous)
    }

    /// The dense logical id already handed out to `hw_id`, or `None` when no
    /// CPU with that hardware id is wired right now.
    ///
    /// The reverse of [`hw_id`](Self::hw_id), and the question bring-up has to
    /// ask *before* it starts a core: a hardware id this registry already
    /// knows is not a CPU waiting to be launched, it is a CPU that is already
    /// running -- possibly the one asking. x86_64 sends INIT to the id the
    /// firmware handed it, and INIT at the boot processor's own LAPIC resets
    /// the machine in the middle of bring-up.
    ///
    /// Only the wired ids are looked at. `hw_of_logical` reads zero in every
    /// slot nobody registered, and zero is the boot CPU's hardware id on all
    /// three architectures, so a scan that trusted the table alone would
    /// answer "hardware id 0 is logical 1" on a machine where logical 1 does
    /// not exist.
    pub fn logical_of_hw(&self, hw_id: u32) -> Option<usize> {
        let mut wired = self.registered.load(Ordering::Acquire);
        while wired != 0 {
            let logical = wired.trailing_zeros() as usize;
            wired &= wired - 1;
            if self.hw_of_logical[logical].load(Ordering::Acquire) == hw_id {
                return Some(logical);
            }
        }
        None
    }

    /// The hardware id to address `logical` with, or `None` when no CPU was
    /// ever given that id.
    ///
    /// Callers must **not** substitute a hardware id of their own for `None`.
    /// Zero in particular is the boot CPU on all three architectures, so
    /// "unknown" resolving to zero does not drop the message — it delivers it
    /// to the BSP, which then flushes a TLB nobody asked it about while the
    /// initiator waits on a CPU that heard nothing.
    pub fn hw_id(&self, logical: usize) -> Option<u32> {
        if logical >= MAX_CORE_NUM {
            return None;
        }
        (self.registered.load(Ordering::Acquire) & (1u64 << logical) != 0)
            .then(|| self.hw_of_logical[logical].load(Ordering::Acquire))
    }

    /// Whether `logical` names a CPU that was registered and not given back.
    pub fn is_registered(&self, logical: usize) -> bool {
        self.hw_id(logical).is_some()
    }

    /// How many dense logical ids have been handed out — the CPU count the
    /// rest of the kernel and userspace read.
    pub fn count(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }

    /// Bitmask of the logical ids that are wired right now.
    pub fn registered_mask(&self) -> u64 {
        self.registered.load(Ordering::Acquire)
    }
}

// ─── Addressing a CPU once its hardware id is known ──────────────────────────

/// Number of CPU interfaces a GICv2 SGI target list can name.
///
/// `GICD_SGIR`'s CPUTargetList field is 8 bits wide, one per CPU *interface*,
/// which is the whole of what GICv2 can address — it has no affinity routing.
pub const GICV2_SGI_TARGETS: u32 = 8;

/// The `GICD_SGIR` CPU-target-list bit for the core whose packed MPIDR
/// affinity is `affinity`, or `None` when GICv2 cannot address that core.
///
/// The target list names CPU **interfaces**, and on the single-cluster systems
/// GICv2 exists on, interface `n` is the core with `Aff0 == n`. A dense logical
/// id is not that number: ids are handed out in the order cores *arrive* at
/// `register_logical_id`, and aarch64 fires every `CPU_ON` before waiting for
/// any of them, so the arrival order is the order the firmware happens to
/// schedule them in — not affinity order. Using the logical id as the target
/// bit therefore aims the IPI at whichever core got that Aff0, and a TLB
/// shootdown that reaches the wrong core is one the initiator waits for
/// forever: the core it asked never flushes, and the core it woke acknowledges
/// nothing on its behalf.
///
/// A core in another cluster (any of Aff1..Aff3 set) is refused rather than
/// having its Aff0 used: two clusters both have an Aff0 0, so the bit would
/// name the wrong core with nothing to distinguish them.
pub fn gicv2_sgi_target(affinity: u32) -> Option<u32> {
    if affinity >> 8 != 0 {
        return None; // not in the boot cluster: GICv2 has no way to say which
    }
    (affinity < GICV2_SGI_TARGETS).then(|| 1u32 << affinity)
}

/// The legacy-SBI hart mask word naming `hart` alone, or `None` when the mask
/// cannot reach it.
///
/// `sbi_rt::legacy::send_ipi` takes one `usize` of bits, so a hart numbered
/// past the word width is a hart this call cannot address. Hart ids are sparse
/// by definition — that is why dense logical ids exist at all — so this is
/// reachable on a real board, and `1 << hart` past the word width is not a
/// no-op: riscv masks the shift amount, so it would ring hart `hart % 64`.
pub fn sbi_hart_mask(hart: usize) -> Option<usize> {
    (hart < usize::BITS as usize).then(|| 1usize << hart)
}

/// How many slots a per-CPU table needs: one per CPU, **plus one**.
///
/// See [`percpu_slot`] for what the extra one is.
pub const PERCPU_SLOTS: usize = MAX_CORE_NUM + 1;

/// The slot a CPU that has no logical id lands in. It belongs to no CPU, so
/// whatever is written there is written to nobody.
pub const QUARANTINE_SLOT: usize = MAX_CORE_NUM;

const _: () = assert!(
    QUARANTINE_SLOT < PERCPU_SLOTS,
    "the quarantine slot must be inside the table it is an index into"
);

/// Which slot of a `[_; PERCPU_SLOTS]` table belongs to `cpu_id`.
///
/// A per-CPU table has to answer *something* for a CPU whose id resolved to
/// nothing (`lock`'s `NO_CPU`), because the caller — the per-CPU block, say —
/// hands out a reference and has nowhere to put a `None`. The answer must not
/// be slot 0. Slot 0 is the boot CPU's, and its per-CPU block holds, among
/// other things, *the thread currently running on it*: two CPUs sharing it
/// means two CPUs that each believe they are running that thread, and both of
/// them writing its quantum, its timer state and its callback depth.
///
/// So the table carries one extra slot that is nobody's, and an unknown CPU
/// scribbles there instead. It is still wrong for two unknown CPUs to share
/// it, but nothing correct is lost when they do — whereas sharing the boot
/// CPU's slot corrupts a CPU that was doing nothing wrong.
#[inline]
pub fn percpu_slot(cpu_id: usize) -> usize {
    if cpu_id < MAX_CORE_NUM {
        cpu_id
    } else {
        QUARANTINE_SLOT
    }
}

/// The hardware ids of the CPUs to start, from a firmware CPU list.
///
/// `cpus` is every processor the firmware lists, in its order, as
/// `(hardware id, enabled)`. The boot CPU is recognised by **its own id**
/// (`boot_id`, read from the hardware by the caller), never by position: the
/// ACPI spec only *asks* firmware to list the BSP first, and a parser that
/// takes the first entry as the BSP never starts an AP that firmware listed
/// ahead of it -- while the real BSP, now filed as an AP, would be sent an
/// INIT. Disabled entries and repeats of an id are dropped, so no CPU is
/// started twice.
pub fn startable_aps(
    cpus: impl IntoIterator<Item = (u32, bool)>,
    boot_id: u32,
) -> alloc::vec::Vec<u32> {
    let mut ids = alloc::vec::Vec::new();
    for (id, enabled) in cpus {
        if enabled && id != boot_id && !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

/// The bring-up registry is one of the two places a CPU id is decided (the
/// other is [`ipi`](super::ipi), which then trusts it to index with), and
/// neither has ever run in CI: the emulator boots one or two cores, and every
/// caller here is behind `target_os = "none"`. What these pin down is what the
/// three architectures used to disagree about, each disagreement being a way
/// for a shootdown to wait forever on a CPU that was never told anything.
#[cfg(test)]
mod topology_tests {
    use super::*;

    /// A fresh registry per test: unlike the IPI queues these are not global,
    /// which is the point of making the registry a value rather than a module
    /// of statics.
    fn topology() -> CpuTopology {
        CpuTopology::new()
    }

    #[test]
    fn the_boot_cpu_gets_logical_zero_and_the_ids_stay_dense() {
        let t = topology();
        assert_eq!(t.register(0x00), Some(0), "the boot CPU is logical 0");
        // Deliberately sparse hardware ids: this is what the map exists for.
        assert_eq!(t.register(0x04), Some(1));
        assert_eq!(t.register(0x20), Some(2));
        assert_eq!(t.count(), 3);
        assert_eq!(t.hw_id(0), Some(0x00));
        assert_eq!(t.hw_id(1), Some(0x04));
        assert_eq!(t.hw_id(2), Some(0x20));
    }

    #[test]
    fn an_id_nobody_was_given_is_unknown_rather_than_the_boot_cpu() {
        let t = topology();
        t.register(0x00);
        // The table under `hw_of_logical` reads zero here, and zero is a valid
        // boot-CPU hardware id on all three architectures. Reporting it would
        // aim this CPU's IPI at the BSP: it flushes a TLB nobody asked about,
        // the intended target hears nothing, and the initiator waits for its
        // acknowledgement in a loop that has no timeout.
        assert_eq!(t.hw_id(1), None);
        assert_eq!(t.hw_id(MAX_CORE_NUM - 1), None);
        assert!(!t.is_registered(1));
    }

    #[test]
    fn an_id_past_the_tables_is_refused_rather_than_shifted_with() {
        let t = topology();
        assert_eq!(t.hw_id(MAX_CORE_NUM), None);
        assert_eq!(t.hw_id(64), None);
        assert_eq!(t.hw_id(usize::MAX), None);
        // `1u64 << logical` is undefined past 63 and on x86 wraps to bit
        // `logical % 64`, so an unchecked id does not merely fail — it answers
        // for a different CPU.
        assert!(!t.is_registered(usize::MAX));
        assert_eq!(t.confirm(MAX_CORE_NUM, 0x99), None);
        assert!(!t.unregister(MAX_CORE_NUM));
    }

    #[test]
    fn one_cpu_too_many_is_refused_without_inflating_the_count() {
        let t = topology();
        for expected in 0..MAX_CORE_NUM {
            assert_eq!(t.register(expected as u32 + 1), Some(expected));
        }
        assert_eq!(t.count(), MAX_CORE_NUM);
        // Firmware that reports more CPUs than the tables hold must not leave
        // the count climbing: `count()` is what `/proc/cpuinfo` and
        // `sched_getaffinity` report, and a plain `fetch_add` that refuses
        // afterwards has already counted the CPU it refused.
        for _ in 0..8 {
            assert_eq!(t.register(0xdead), None);
        }
        assert_eq!(t.count(), MAX_CORE_NUM, "a refused CPU was still counted");
        assert_eq!(t.registered_mask().count_ones() as usize, MAX_CORE_NUM);
    }

    #[test]
    fn a_cpu_that_never_started_gives_its_id_back() {
        let t = topology();
        t.register(0x00);
        let logical = t.register(0x04).unwrap();
        assert_eq!(t.count(), 2);
        // The AP had its id before it was launched — that is the point, its
        // very first lock must resolve to the right per-CPU slot — so a launch
        // that fails has to undo it.
        assert!(t.unregister(logical));
        assert_eq!(t.count(), 1, "a CPU that never ran is still counted");
        assert_eq!(t.hw_id(logical), None, "a dead CPU is still addressable");
        // And the id is handed out again to the next CPU that can use it.
        assert_eq!(t.register(0x08), Some(logical));
        assert_eq!(t.hw_id(logical), Some(0x08));
    }

    #[test]
    fn only_the_newest_id_can_be_given_back_but_any_of_them_can_be_silenced() {
        let t = topology();
        t.register(0x00);
        t.register(0x04);
        t.register(0x20);
        assert_eq!(t.count(), 3);
        // Returning a middle id would leave a hole in numbering that the whole
        // kernel indexes with and counts, so the count stands.
        assert!(!t.unregister(1));
        assert_eq!(t.count(), 3);
        // The bit goes regardless: whatever the count says, a CPU that will
        // never run must stop being a legal IPI destination.
        assert_eq!(t.hw_id(1), None);
        assert_eq!(t.hw_id(2), Some(0x20), "an unrelated CPU was silenced too");
    }

    #[test]
    fn a_cpu_that_reads_its_own_id_late_corrects_the_provisional_one() {
        let t = topology();
        let logical = t.register(0x04).unwrap();
        // The id seeded from firmware (or read through the wrong LAPIC
        // interface) disagrees with what the CPU itself reports.
        assert_eq!(t.confirm(logical, 0x1004), Some(0x04));
        assert_eq!(
            t.hw_id(logical),
            Some(0x1004),
            "IPIs would still go to the id firmware guessed"
        );
        // A confirmation that agrees is not worth reporting.
        assert_eq!(t.confirm(logical, 0x1004), None);
    }

    #[test]
    fn a_confirmation_wires_an_id_that_was_never_registered() {
        let t = topology();
        // Nothing to disagree with, so nothing is reported — but the CPU is
        // addressable afterwards, which is what the caller asked for.
        assert_eq!(t.confirm(3, 0x0c), None);
        assert_eq!(t.hw_id(3), Some(0x0c));
    }

    #[test]
    fn a_wide_hardware_id_survives_the_table() {
        let t = topology();
        // x2APIC ids are full 32-bit values. Keeping them in a byte — which is
        // what the `lock` crate's direct table can hold — aliases two CPUs onto
        // one entry and sends everything addressed to one of them to the other.
        let logical = t.register(0xdead_beef).unwrap();
        assert_eq!(t.hw_id(logical), Some(0xdead_beef));
        let top = t.register(u32::MAX).unwrap();
        assert_eq!(t.hw_id(top), Some(u32::MAX));
    }

    #[test]
    fn the_registered_mask_names_exactly_the_cpus_that_are_addressable() {
        let t = topology();
        for hw in 0..5u32 {
            t.register(hw * 4);
        }
        assert_eq!(t.registered_mask(), 0b11111);
        t.unregister(4);
        assert_eq!(t.registered_mask(), 0b01111);
        for logical in 0..MAX_CORE_NUM {
            assert_eq!(
                t.is_registered(logical),
                t.registered_mask() & (1u64 << logical) != 0,
                "the mask and the lookup disagree about CPU {}",
                logical
            );
        }
    }

    #[test]
    fn the_last_id_the_tables_hold_is_a_usable_one() {
        let t = topology();
        // Distinct hardware ids, because one CPU registered twice keeps the one
        // id it has: filling the table takes as many real cores as it holds.
        for i in 0..MAX_CORE_NUM - 1 {
            t.register(i as u32);
        }
        let last = t.register(0x7f).unwrap();
        assert_eq!(last, MAX_CORE_NUM - 1);
        // `1u64 << 63` is the last bit that fits; one more and the mask, not
        // the bounds check, is what gives way.
        assert_eq!(t.hw_id(last), Some(0x7f));
        assert!(t.registered_mask() & (1u64 << last) != 0);
    }

    // ── addressing a CPU once its hardware id is known ─────────────────────

    #[test]
    fn the_gic_target_bit_is_the_cores_affinity_not_the_order_it_booted() {
        // Ids are handed out in arrival order and aarch64 fires every CPU_ON
        // before waiting for any of them, so this is the ordinary case, not a
        // contrived one: logical 1 is whichever core got there first.
        let t = topology();
        t.register(0x00); // the boot CPU, Aff0 = 0
        let logical = t.register(0x03).unwrap(); // Aff0 = 3, arrived second
        assert_eq!(logical, 1);
        let affinity = t.hw_id(logical).unwrap();
        assert_eq!(
            gicv2_sgi_target(affinity),
            Some(1 << 3),
            "the SGI would have gone to the core with Aff0 = 1"
        );
    }

    #[test]
    fn every_interface_the_gic_target_list_holds_gets_its_own_bit() {
        for aff0 in 0..GICV2_SGI_TARGETS {
            assert_eq!(gicv2_sgi_target(aff0), Some(1 << aff0));
        }
        // The field is 8 bits wide and that is all of GICv2's addressing.
        assert_eq!(gicv2_sgi_target(GICV2_SGI_TARGETS), None);
        assert_eq!(gicv2_sgi_target(63), None);
        assert_eq!(gicv2_sgi_target(u32::MAX), None);
    }

    #[test]
    fn a_core_outside_the_boot_cluster_has_no_gic_target_bit() {
        // Aff1 = 1, Aff0 = 2: a second cluster. Its Aff0 collides with the boot
        // cluster's core 2, and the target list has no field to tell them
        // apart, so naming the bit would aim the IPI at the wrong core.
        assert_eq!(gicv2_sgi_target(0x0000_0102), None);
        assert_eq!(gicv2_sgi_target(0x0001_0000), None);
        assert_eq!(gicv2_sgi_target(0x0100_0000), None);
    }

    #[test]
    fn a_hart_the_sbi_mask_cannot_reach_is_refused_rather_than_wrapped() {
        assert_eq!(sbi_hart_mask(0), Some(1));
        assert_eq!(sbi_hart_mask(63), Some(1usize << 63));
        // `1 << 64` on riscv masks the shift amount to 0, so the mask would
        // name hart 0 — the boot hart — instead of naming nothing.
        assert_eq!(sbi_hart_mask(usize::BITS as usize), None);
        assert_eq!(sbi_hart_mask(usize::MAX), None);
    }

    #[test]
    fn concurrent_bring_up_never_hands_the_same_id_to_two_cpus() {
        // Two APs registering at once share one `PercpuBlock`, one GS slot and
        // one scheduler slot if they get the same id — silent cross-CPU memory
        // corruption, and the reason x86_64's trampoline has a slot-consumed
        // handshake at all.
        use std::sync::Arc;
        static T: CpuTopology = CpuTopology::new();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let threads: Vec<_> = (0..8u32)
            .map(|hw| {
                let seen = Arc::clone(&seen);
                std::thread::spawn(move || {
                    if let Some(logical) = T.register(hw) {
                        seen.lock().unwrap().push(logical);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let mut ids = seen.lock().unwrap().clone();
        ids.sort_unstable();
        let unique = ids.len();
        ids.dedup();
        assert_eq!(
            ids.len(),
            unique,
            "two CPUs were handed the same logical id"
        );
        assert_eq!(ids.len(), 8);
        assert_eq!(T.count(), 8);
    }
}

#[cfg(test)]
mod percpu_slot_tests {
    use super::*;

    #[test]
    fn every_real_cpu_keeps_its_own_slot() {
        for cpu in 0..MAX_CORE_NUM {
            assert_eq!(percpu_slot(cpu), cpu);
        }
    }

    #[test]
    fn a_cpu_with_no_logical_id_does_not_land_on_the_boot_cpu() {
        // `lock`'s NO_CPU, and anything else past the tables.
        for cpu in [MAX_CORE_NUM, MAX_CORE_NUM + 1, 255, usize::MAX] {
            let slot = percpu_slot(cpu);
            assert_ne!(slot, 0, "cpu {} took the boot CPU's slot", cpu);
            assert_eq!(slot, QUARANTINE_SLOT);
        }
    }

    #[test]
    fn the_quarantine_slot_belongs_to_no_cpu() {
        // It is inside the table by `const _: () = assert!` at its definition;
        // what a test has to pin is that no real CPU is ever given it.
        assert!((0..MAX_CORE_NUM).all(|cpu| percpu_slot(cpu) != QUARANTINE_SLOT));
    }
}

/// The two halves of one map, checked against each other.
///
/// A CPU's identity is kept twice, on purpose and in two crates: the reverse
/// map (logical -> hardware) lives here, because that is what addresses an
/// IPI, and the forward map (hardware -> logical) lives in `lock`, because
/// that is what answers "who am I?" on every lock acquire — and `lock` cannot
/// depend on this crate. Nothing else checks that the two say the same thing.
///
/// The SMP bring-up writes both for every CPU it starts and clears both for
/// every id it takes back. A CPU present in one and not the other is not half
/// registered; it is broken in a specific, named way, and each direction
/// breaks it differently. These tests are what pins that.
#[cfg(test)]
mod both_directions_tests {
    use super::*;
    use lock::cpuid::{LogicalIdMap, NO_CPU};

    /// What the bring-up does for a CPU it starts: `register_cpu` in
    /// `bare/arch/*/…`, on all three architectures.
    fn bring_up(topo: &CpuTopology, ids: &LogicalIdMap, hw: u32) -> usize {
        let logical = topo.register(hw).expect("table full");
        assert!(ids.register(hw, logical as u8));
        logical
    }

    /// What it does for an id it takes back: `unregister_cpu`.
    fn take_back(topo: &CpuTopology, ids: &LogicalIdMap, logical: usize) {
        topo.unregister(logical);
        ids.unregister(logical as u8);
    }

    #[test]
    fn a_cpu_that_came_up_is_answered_the_same_way_by_both_maps() {
        let topo = CpuTopology::new();
        let ids = LogicalIdMap::new();
        let logical = bring_up(&topo, &ids, 0x1234_5678);
        assert_eq!(topo.hw_id(logical), Some(0x1234_5678));
        assert_eq!(ids.resolve(0x1234_5678), logical as u8);
    }

    #[test]
    fn an_id_taken_back_leaves_no_cpu_behind_in_either_map() {
        // Taken back only here, the CPU keeps resolving to a live logical id
        // in `lock` — so every kernel lock, `percpu::register` and the
        // scheduler accept it — while `hw_id` is already `None`, so **no IPI
        // can reach it**. A CPU that runs, takes locks and cannot be signalled
        // is a shootdown initiator waiting, without a timeout, for an
        // acknowledgement that cannot come.
        let topo = CpuTopology::new();
        let ids = LogicalIdMap::new();
        bring_up(&topo, &ids, 0x10);
        let doomed = bring_up(&topo, &ids, 0x20);
        take_back(&topo, &ids, doomed);
        assert_eq!(topo.hw_id(doomed), None);
        assert_eq!(
            ids.resolve(0x20),
            NO_CPU,
            "the AP that never started still answers as a live CPU"
        );
    }

    #[test]
    fn the_ap_that_never_started_does_not_share_an_id_with_the_next_one() {
        // `unregister` hands the id straight back to be reissued, and the
        // callers' own comments say the dead AP may still wake up later. Two
        // CPUs on one logical id share `lock`'s interrupt-disable depth, the
        // per-CPU block and the scheduler's runtime slot.
        let topo = CpuTopology::new();
        let ids = LogicalIdMap::new();
        bring_up(&topo, &ids, 0x10);
        let doomed = bring_up(&topo, &ids, 0x20);
        take_back(&topo, &ids, doomed);
        let reissued = bring_up(&topo, &ids, 0x30);
        assert_eq!(reissued, doomed, "the id was not actually given back");
        assert_eq!(ids.resolve(0x30), reissued as u8);
        assert_eq!(ids.resolve(0x20), NO_CPU);
        assert_eq!(topo.hw_id(reissued), Some(0x30));
    }

    #[test]
    fn confirming_a_late_hardware_id_keeps_both_maps_in_step() {
        // `ap_confirm_apic_id`: the AP's first self-registration sees only the
        // low 8 bits of its LAPIC id, because INIT leaves every AP in xAPIC
        // mode. The authoritative id arrives later and both maps have to take
        // it, or the IPIs go to a core that does not exist.
        let topo = CpuTopology::new();
        let ids = LogicalIdMap::new();
        bring_up(&topo, &ids, 0x10);
        let logical = bring_up(&topo, &ids, 0x21);
        let real = 0x1_0021;
        assert_eq!(topo.confirm(logical, real), Some(0x21));
        assert!(ids.register(real, logical as u8));
        assert_eq!(topo.hw_id(logical), Some(real));
        assert_eq!(ids.resolve(real), logical as u8);
        assert_eq!(
            ids.resolve(0x21),
            NO_CPU,
            "the provisional id still names this CPU"
        );
    }

    #[test]
    fn a_hardware_id_too_wide_for_a_byte_is_not_truncated_by_either_map() {
        // An x2APIC id is 32 bits. Truncating it to a byte aliases two CPUs
        // onto one entry and sends everything addressed to one of them, TLB
        // shootdowns included, to the other.
        let topo = CpuTopology::new();
        let ids = LogicalIdMap::new();
        let a = bring_up(&topo, &ids, 0x0000_0007);
        let b = bring_up(&topo, &ids, 0x1234_0007);
        assert_ne!(a, b);
        assert_eq!(ids.resolve(0x0000_0007), a as u8);
        assert_eq!(ids.resolve(0x1234_0007), b as u8);
        assert_eq!(topo.hw_id(a), Some(0x0000_0007));
        assert_eq!(topo.hw_id(b), Some(0x1234_0007));
    }

    #[test]
    fn filling_the_table_stops_both_maps_at_the_same_cpu() {
        // One map accepting a CPU the other refused is the drift this registry
        // was written to end: an id that passes every `< MAX_CORE_NUM` check
        // nowhere, with a forward-map entry pointing at a per-CPU slot it
        // shares with somebody else.
        let topo = CpuTopology::new();
        let ids = LogicalIdMap::new();
        for i in 0..MAX_CORE_NUM {
            bring_up(&topo, &ids, 0x1000 + i as u32);
        }
        assert_eq!(topo.register(0xdead), None);
        assert!(!ids.register(0xdead, MAX_CORE_NUM as u8));
        assert_eq!(ids.resolve(0xdead), NO_CPU);
    }
}

/// One hardware CPU, one dense logical id.
///
/// The registry is the last place that can hold this: above it nothing sees a
/// hardware id again, so a physical core holding two logical ids is invisible
/// from there — and it is not a cosmetic double-count. Both ids answer
/// [`hw_id`](CpuTopology::hw_id) with the same hardware id, so a shootdown
/// addressed to both reaches one core and its initiator waits for two
/// acknowledgements in the loop that has no timeout; [`count`](
/// CpuTopology::count) is what userspace reads as the CPU count through
/// `/proc/cpuinfo` and `sched_getaffinity`; and on x86_64 the bring-up was
/// about to send INIT to that id, which — when the id is the boot processor's
/// own — resets the machine in the middle of bring-up.
///
/// It is reachable without any firmware being wrong on purpose. The `acpi`
/// crate names the boot processor by MADT *order*, the first Local APIC entry
/// it reads, and never compares it against the id of the CPU actually running.
#[cfg(test)]
mod one_cpu_one_id_tests {
    use super::*;
    use lock::cpuid::{LogicalIdMap, NO_CPU};

    #[test]
    fn the_same_hardware_cpu_registered_twice_keeps_one_logical_id() {
        let t = CpuTopology::new();
        assert_eq!(t.register(0x00), Some(0));
        assert_eq!(t.register(0x04), Some(1));
        assert_eq!(
            t.register(0x04),
            Some(1),
            "the second registration handed out a second id for one core"
        );
        assert_eq!(
            t.count(),
            2,
            "the CPU count gained a core that does not exist, and that count is \
             what /proc/cpuinfo and sched_getaffinity report"
        );
        assert_eq!(t.hw_id(2), None, "logical 2 answers for a CPU nobody has");
    }

    #[test]
    fn a_second_registration_of_one_cpu_does_not_spend_an_id_a_real_cpu_needs() {
        let t = CpuTopology::new();
        for i in 0..MAX_CORE_NUM - 1 {
            assert_eq!(t.register(0x100 + i as u32), Some(i));
        }
        // One slot left. A CPU the registry already knows must not take it.
        assert_eq!(t.register(0x100), Some(0));
        assert_eq!(
            t.register(0xbeef),
            Some(MAX_CORE_NUM - 1),
            "a duplicate consumed the last id, so the last real core got none"
        );
        assert_eq!(t.register(0xf00d), None);
    }

    #[test]
    fn the_boot_cpu_listed_among_the_application_processors_is_recognised() {
        // Exactly what x86_64 bring-up faces: the BSP registers itself first,
        // then walks the AP list the MADT gave it. `logical_of_hw` answering
        // `Some` is the whole of what stops `send_init_ipi` at the boot
        // processor's own LAPIC.
        let t = CpuTopology::new();
        let bsp = 0x1e;
        assert_eq!(t.register(bsp), Some(0));
        for &ap in &[0x20u32, bsp, 0x22] {
            if let Some(known) = t.logical_of_hw(ap) {
                assert_eq!(known, 0, "the id already held is the BSP's");
                continue;
            }
            assert!(t.register(ap).is_some());
        }
        assert_eq!(t.count(), 3, "the BSP was started as if it were an AP");
        assert_eq!(t.hw_id(1), Some(0x20));
        assert_eq!(t.hw_id(2), Some(0x22));
    }

    #[test]
    fn a_core_the_firmware_lists_twice_is_started_once() {
        // What the bring-up loop consults, over a list with one core in it
        // twice — a firmware quirk, not a corrupted table. Each extra entry
        // cost a 256 KiB AP stack and a phantom core in the CPU count.
        let t = CpuTopology::new();
        let mut launched = 0usize;
        for &ap in &[0x40u32, 0x41, 0x40, 0x41, 0x42] {
            if t.logical_of_hw(ap).is_none() {
                assert!(t.register(ap).is_some());
                launched += 1;
            }
        }
        assert_eq!(launched, 3, "one core was launched twice");
        assert_eq!(t.count(), 3);
    }

    #[test]
    fn a_hardware_id_nobody_registered_has_no_logical_id() {
        let t = CpuTopology::new();
        t.register(0x07);
        assert_eq!(t.logical_of_hw(0x08), None);
        assert_eq!(t.logical_of_hw(0xffff_ffff), None);
    }

    #[test]
    fn hardware_id_zero_is_told_apart_from_the_slots_nobody_wired() {
        // `hw_of_logical` reads zero in every slot nobody registered, and zero
        // is the boot CPU's hardware id on all three architectures. A scan
        // that trusted the table instead of the `registered` mask would answer
        // "hardware id 0 is logical 1" on a machine that has one core, and the
        // bring-up would then skip the real boot CPU as already known.
        let t = CpuTopology::new();
        assert_eq!(t.register(0x05), Some(0));
        assert_eq!(
            t.logical_of_hw(0x00),
            None,
            "an empty slot answered for hardware id 0"
        );
        assert_eq!(t.logical_of_hw(0x05), Some(0));
        // And once a CPU really does have hardware id 0, it is found.
        assert_eq!(t.register(0x00), Some(1));
        assert_eq!(t.logical_of_hw(0x00), Some(1));
    }

    #[test]
    fn an_id_given_back_stops_answering_for_the_cpu_it_named() {
        let t = CpuTopology::new();
        t.register(0x00);
        assert_eq!(t.register(0x30), Some(1));
        assert!(t.unregister(1));
        assert_eq!(
            t.logical_of_hw(0x30),
            None,
            "an AP that was never startable still answers for its LAPIC id, so \
             bring-up would skip the core when firmware lists it again"
        );
        // The stale hardware id is still in the table — only the mask says it
        // is not wired, which is what the scan has to honour.
        assert_eq!(t.register(0x30), Some(1));
        assert_eq!(t.logical_of_hw(0x30), Some(1));
    }

    #[test]
    fn a_reused_id_answers_for_its_new_cpu_and_not_the_old_one() {
        let t = CpuTopology::new();
        t.register(0x00);
        assert_eq!(t.register(0x30), Some(1));
        assert!(t.unregister(1));
        assert_eq!(t.register(0x31), Some(1));
        assert_eq!(t.logical_of_hw(0x31), Some(1));
        assert_eq!(
            t.logical_of_hw(0x30),
            None,
            "logical 1 still answers for the CPU it used to be"
        );
    }

    #[test]
    fn a_cpu_that_turns_out_to_be_another_cpu_can_be_noticed_before_it_is_confirmed() {
        // The ids bring-up knows are provisional: the MADT's, and the 8-bit one
        // an AP can read before its own LAPIC leaves xAPIC mode. When the truth
        // an AP reports is a hardware id another logical id already holds, the
        // two alias from that moment on, and `confirm` alone cannot say so —
        // it only reports the id it replaced.
        let t = CpuTopology::new();
        assert_eq!(t.register(0x04), Some(0));
        assert_eq!(t.register(0x99), Some(1));
        // Logical 1 wakes up and reports 0x04, which is logical 0's.
        assert_eq!(
            t.logical_of_hw(0x04),
            Some(0),
            "the alias is invisible, so two logical ids IPI one core in silence"
        );
        assert_eq!(t.confirm(1, 0x04), Some(0x99));
    }

    #[test]
    fn the_boot_cpu_in_the_ap_list_does_not_get_a_second_identity_in_either_map() {
        // The forward map is the half that costs the running CPU. A second
        // `set_logical_cpu_id` for the BSP's own LAPIC id replaces the identity
        // it is already running under, so `lock` brackets its guards on another
        // CPU's depth counter while its per-CPU block still says logical 0 —
        // the split that makes `pop_off` panic on a lock it is told it does not
        // hold.
        let topo = CpuTopology::new();
        let ids = LogicalIdMap::new();
        let bsp = 0x1e;
        assert_eq!(topo.register(bsp), Some(0));
        assert!(ids.register(bsp, 0));
        for &ap in &[0x20u32, bsp] {
            if topo.logical_of_hw(ap).is_some() {
                continue;
            }
            let logical = topo.register(ap).expect("table full");
            assert!(ids.register(ap, logical as u8));
        }
        assert_eq!(
            ids.resolve(bsp),
            0,
            "the BSP now resolves to another CPU's logical id"
        );
        assert_eq!(ids.resolve(0x20), 1);
        assert_eq!(ids.resolve(0x21), NO_CPU);
        assert_eq!(topo.count(), 2);
    }

    /// A sixteen-thread machine numbered the way firmware numbers one: APIC
    /// id bit 0 is the thread within the core, so 0 and 1 are one core's two
    /// threads, 2 and 3 the next core's, and so on.
    #[test]
    fn two_threads_per_core_pair_up_by_the_smt_bit() {
        let topo = CpuTopology::new();
        for apic in 0..16u32 {
            assert_eq!(topo.register(apic), Some(apic as usize));
        }
        assert!(topo.set_smt_shift(1));
        for logical in 0..16usize {
            let sibling = logical ^ 1;
            assert_eq!(
                topo.siblings_mask(logical),
                1u64 << sibling,
                "logical {logical} should pair with {sibling}"
            );
        }
    }

    /// Firmware that enumerates every core's first thread before any second
    /// thread (APIC ids 0,2,4,… then 1,3,5,…) pairs up by the same rule: the
    /// mask is over hardware ids, never over logical ones.
    #[test]
    fn the_pairing_is_by_hardware_id_and_not_by_logical_order() {
        let topo = CpuTopology::new();
        let order = [0u32, 2, 4, 6, 1, 3, 5, 7];
        for (logical, apic) in order.iter().enumerate() {
            assert_eq!(topo.register(*apic), Some(logical));
        }
        assert!(topo.set_smt_shift(1));
        // Logical 0 holds APIC 0; its sibling is APIC 1, which is logical 4.
        assert_eq!(topo.siblings_mask(0), 1u64 << 4);
        assert_eq!(topo.siblings_mask(4), 1u64 << 0);
        assert_eq!(topo.siblings_mask(3), 1u64 << 7, "APIC 6 pairs with APIC 7");
    }

    /// Four threads per core, which is a shift of two: the mask holds the
    /// other three and never the CPU asking.
    #[test]
    fn four_threads_per_core_leave_three_siblings_each() {
        let topo = CpuTopology::new();
        for apic in 0..8u32 {
            topo.register(apic).unwrap();
        }
        assert!(topo.set_smt_shift(2));
        assert_eq!(topo.siblings_mask(1), 0b1101);
        assert_eq!(topo.siblings_mask(6), 0b1111_0000 & !(1 << 6));
    }

    /// Everything that means "nothing known": an unmeasured machine, one
    /// thread per core, a CPU nobody wired, and a shift wide enough to move
    /// every bit out of a hardware id — which would otherwise make the whole
    /// machine one core.
    #[test]
    fn an_unknown_or_flat_topology_reports_no_siblings() {
        let topo = CpuTopology::new();
        for apic in 0..4u32 {
            topo.register(apic).unwrap();
        }
        assert_eq!(topo.smt_shift(), SMT_SHIFT_UNKNOWN);
        assert_eq!(topo.siblings_mask(0), 0, "unmeasured");
        assert!(topo.set_smt_shift(0));
        assert_eq!(topo.siblings_mask(0), 0, "one thread per core");
        assert!(topo.set_smt_shift(1));
        assert_eq!(topo.siblings_mask(MAX_CORE_NUM), 0, "out of range");
        assert_eq!(topo.siblings_mask(9), 0, "never registered");
        assert!(
            !topo.set_smt_shift(32),
            "a shift that empties the id is refused"
        );
        assert_eq!(topo.smt_shift(), 1, "and leaves the measured one alone");
    }

    /// A CPU given its id back stops being anybody's sibling: it is a core
    /// that will never run, and placing work beside it is placing work beside
    /// nothing.
    #[test]
    fn a_cpu_that_gave_its_id_back_is_nobodys_sibling() {
        let topo = CpuTopology::new();
        for apic in 0..4u32 {
            topo.register(apic).unwrap();
        }
        assert!(topo.set_smt_shift(1));
        assert_eq!(topo.siblings_mask(2), 1 << 3);
        assert!(topo.unregister(3));
        assert_eq!(topo.siblings_mask(2), 0);
    }
}

#[cfg(test)]
mod startable_aps_tests {
    use super::startable_aps;

    #[test]
    fn the_bsp_is_found_by_id_not_by_position() {
        // Firmware listed an AP (APIC 2) before the BSP (APIC 0): both APs start.
        let cpus = [(2, true), (0, true), (4, true)];
        assert_eq!(startable_aps(cpus, 0), [2, 4]);
    }

    #[test]
    fn disabled_and_repeated_entries_are_dropped() {
        let cpus = [(0, true), (1, false), (2, true), (2, true), (3, true)];
        assert_eq!(startable_aps(cpus, 0), [2, 3]);
    }

    #[test]
    fn a_bsp_absent_from_the_list_costs_nothing() {
        assert_eq!(startable_aps([(1, true), (2, true)], 0), [1, 2]);
        assert!(startable_aps([(0, true)], 0).is_empty());
        assert!(startable_aps([], 0).is_empty());
    }

    #[test]
    fn x2apic_ids_are_kept_whole() {
        assert_eq!(
            startable_aps([(0x100, true), (0x101, true)], 0x100),
            [0x101]
        );
    }
}
