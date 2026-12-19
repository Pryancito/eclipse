//! x86_64 Symmetric Multi-Processing startup.
//!
//! Brings up application processors using the LAPIC INIT/SIPI sequence.
//! The AP trampoline is assembled inline (avoiding x86-smpboot's Rust code
//! which causes R_X86_64_64 against local symbol link errors).
//! AP LAPIC IDs are enumerated from the ACPI MADT.

use alloc::vec::Vec;
use core::arch::global_asm;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use acpi::{AcpiHandler, AcpiTables, PhysicalMapping};
use x86::controlregs::cr3;

use crate::common::cpu_topology::CpuTopology;
use crate::{mem::phys_to_virt, CachePolicy, MMUFlags, KCONFIG};

const PAGE_SIZE: usize = 4096;

// Per-AP stacks: 256 KB each, allocated from the kernel heap on demand.
const STACK_SIZE: usize = 256 * 1024;
// AP stacks are allocated via `Layout::from_size_align(STACK_SIZE, PAGE_SIZE)`,
// which requires the size to be a multiple of the (page) alignment.
const _: () = assert!(STACK_SIZE.is_multiple_of(PAGE_SIZE));
// At most MAX_CORE_NUM logical CPUs total; the BSP is logical 0, so up to
// MAX_CORE_NUM - 1 application processors.
const MAX_APS: usize = crate::config::MAX_CORE_NUM - 1;

/// Best-effort cap (in ~1 ms rdtsc-spin iterations) for the single barrier that
/// waits for every launched AP to come online. Sized so genuinely working APs on
/// real hardware — which come up in parallel within tens of milliseconds — are
/// always caught, while a straggler starved under single-threaded QEMU TCG costs
/// at most this much boot time before we proceed and let it join during the
/// subsequent I/O. The system tolerates a late join (see the barrier comment),
/// so this is a nicety for a populated online set, not a correctness gate.
const AP_ONLINE_WAIT_MS: usize = 2_000;

// Trampoline lives at physical 0x6000; SIPI vector = 6
const TRAMPOLINE_PADDR: usize = 0x6000;
const SIPI_VECTOR: u8 = 6;

// Data slots in the trampoline page (physical addresses):
const SLOT_LOGICAL: usize = 0x6FD8; // u8: dense logical CPU id for the starting AP
const SLOT_STACK: usize = 0x6FE8; // usize: AP initial RSP
const SLOT_ENTRY: usize = 0x6FF0; // usize: 64-bit entry function
const SLOT_CR3: usize = 0x6FF8; // u32:   BSP CR3 (PML4 physical)

/// Where the 16-bit trampoline points `esp` before the far jump.
///
/// A mirror of the assembly's `.equ temp_stack_top`, which cannot read a Rust
/// constant: the `global_asm!` below spells every one of these addresses out
/// again as a literal. That duplication is the whole reason for the assertions
/// that follow — the two halves have to agree, and nothing but a person
/// reading both made them.
const TEMP_STACK_TOP: usize = 0x6FD8;

/// The lowest address any slot occupies. The temporary stack grows *down* from
/// [`TEMP_STACK_TOP`], so its first push lands at `TEMP_STACK_TOP - 8`.
const LOWEST_SLOT: usize = SLOT_LOGICAL;

// ── the layout, checked rather than described ────────────────────────────────
//
// These addresses live twice: once as the Rust constants above, and once as
// literals inside the `global_asm!` block, which cannot see them. A comment
// used to be all that held the two halves together, and it did not even list
// `SLOT_LOGICAL` — the slot whose corruption makes two APs share one logical
// id, one `PercpuBlock`, one GS base and one scheduler slot. That is the
// failure `AP_SLOT_CONSUMED` exists to prevent from the BSP side; there was
// nothing watching the AP's own side of the same page.

/// The SIPI vector *is* the trampoline's page number: the AP starts executing
/// at `vector << 12`. Change one without the other and every AP begins at an
/// address holding no code at all.
const _: () = assert!(
    TRAMPOLINE_PADDR == (SIPI_VECTOR as usize) << 12,
    "the SIPI vector and the trampoline address are the same number: vector << 12"
);

/// The slots have to be in the page the BSP identity-maps and writes through,
/// and in ascending order with room for what each one holds.
const _: () = assert!(
    SLOT_LOGICAL < SLOT_STACK
        && SLOT_STACK + 8 <= SLOT_ENTRY
        && SLOT_ENTRY + 8 <= SLOT_CR3
        && SLOT_CR3 + 4 <= TRAMPOLINE_PADDR + 2 * PAGE_SIZE,
    "the trampoline slots overlap each other or run off the mapped region"
);

/// The AP's temporary stack must not grow into the slots it is about to read.
///
/// It topped out at `0x6FE0`, eight bytes above `SLOT_LOGICAL` — so the first
/// push of that stack lands exactly on the dense logical CPU id the AP has not
/// read yet. Nothing pushes today (the 16-bit stretch does `lgdt` and a far
/// jump, and `rsp` is reloaded from `SLOT_STACK` before the first `call`), so
/// this never fired; it was one added instruction, or one exception pushing a
/// frame, away from handing two APs the same id and corrupting each other's
/// per-CPU state in silence. The stack now tops out *at* the lowest slot and
/// grows away from all of them, and this says so in a form that cannot rot.
const _: () = assert!(
    TEMP_STACK_TOP <= LOWEST_SLOT,
    "the AP's temporary stack grows into the trampoline slots it must read"
);

/// How much room the trampoline blob has before it would overwrite the slots.
const TRAMPOLINE_CODE_ROOM: usize = LOWEST_SLOT - TRAMPOLINE_PADDR;

// ─── Trampoline assembly ──────────────────────────────────────────────────────
//
// Copied verbatim from x86-smpboot/src/boot_ap.S and included here so only
// the assembly object is linked (not the crate's Rust helper functions, which
// emit R_X86_64_64 against local symbols that the bare-metal linker rejects).
//
// Memory map within physical page 0x6000:
//   +0x000 : 16-bit/32-bit/64-bit trampoline code  (from ap_trampoline_start)
//   ...    : free, and the AP's temporary stack grows down through it
//   +0x6FD8: SLOT_LOGICAL (dense logical cpu id, u8) — and temp_stack_top
//   +0x6FE8: SLOT_STACK (stack top)
//   +0x6FF0: SLOT_ENTRY (entry fn ptr)
//   +0x6FF8: SLOT_CR3   (PML4 physical addr, u32)
//
// Every address here appears again as a literal in the assembly below, which
// cannot read the Rust constants. The `const _: () = assert!` block above is
// what actually holds the two halves together.

global_asm!(
    // ── Symbolic constants (identical to boot_ap.S) ──
    ".equ ap_start64_paddr,      ap_trampoline64 - ap_trampoline_start + 0x6000",
    ".equ gdt_64_paddr,          gdt_64_smp     - ap_trampoline_start + 0x6000",
    ".equ gdt_64_pointer_paddr,  gdt_64_ptr_smp - ap_trampoline_start + 0x6000",
    ".equ cr3_ptr,   0x6ff8",
    ".equ entry_ptr, 0x6ff0",
    ".equ stack_ptr, 0x6fe8",
    // Tops out AT the lowest slot and grows away from every one of them, so a
    // push can never land on the id the AP has not read yet. See
    // `TEMP_STACK_TOP`.
    ".equ temp_stack_top, 0x6fd8",
    ".section .text",
    ".code16",
    ".global ap_trampoline_start",
    ".global ap_trampoline_end",
    "ap_trampoline_start:",
    "  cli",
    "  xor  ax, ax",
    "  mov  ds, ax",
    "  mov  es, ax",
    "  mov  ss, ax",
    // CR4: PAE(5) | PGE(7) | OSFXSR(9) | OSXMMEXCPT(10)
    "  mov  eax, cr4",
    "  or   eax, (1 << 5) | (1 << 7) | (1 << 9) | (1 << 10)",
    "  mov  cr4, eax",
    // CR3
    "  mov  eax, [cr3_ptr]",
    "  mov  cr3, eax",
    // EFER: LME(8) | NXE(11)
    "  mov  ecx, 0xC0000080",
    "  rdmsr",
    "  or   eax, (1 << 8) | (1 << 11)",
    "  wrmsr",
    // CR0: PE(0) | MP(1) | NE(5) | WP(16) | PG(31)
    //
    // NE (Numeric Error, bit 5) is required by VMX: IA32_VMX_CR0_FIXED0 has it
    // set on Intel, so VMXON refuses a CPU without it. The BSP gets it from the
    // firmware; without it here every AP failed to switch VT-x on and
    // KVM_CREATE_VCPU returned ENODEV on any thread not running on the BSP.
    //
    // WP (Write Protect, bit 16) is LOAD-BEARING and must match the BSP, which
    // runs with WP=1 (rboot re-enables it before entering the kernel). With
    // WP=0 a *supervisor*-mode store to a read-only page SUCCEEDS SILENTLY
    // instead of faulting — so a kernel `copy_to_user` (e.g. recvfrom writing
    // downloaded bytes) onto a page that maps the shared read-only ZERO_FRAME
    // (a demand-zero heap page that was read-faulted first) would write into
    // the GLOBAL ZERO_FRAME instead of triggering the copy-on-write that a
    // WP=1 fault performs. That poisons every future demand-zero page, and
    // allocators that assume fresh pages are zero (apk's mimalloc: "corrupted
    // free list entry") abort deterministically. It only surfaced once anon
    // mmap became demand-paged (before that every anon page owned a private
    // frame, so the AP's WP=0 write was harmless); it is also a general
    // integrity hole against any AP-side write to shared RO pages (library
    // .text/.rodata), so the APs must carry WP=1 exactly like the BSP.
    "  mov  eax, cr0",
    "  or   eax, (1 << 0) | (1 << 1) | (1 << 5) | (1 << 16) | (1 << 31)",
    "  mov  cr0, eax",
    // Temporary stack
    "  mov  esp, temp_stack_top",
    // Load 64-bit GDT
    "  lgdt [gdt_64_pointer_paddr]",
    // Far-jump to 64-bit code. Encoded by hand (66 EA imm32 sel16): the
    // 16-bit push/retf pair mixes operand sizes and is fragile across
    // hypervisors/emulators; the direct ljmpl is the canonical switch.
    "  .byte 0x66, 0xea",
    "  .long ap_start64_paddr",
    "  .word 0x8",
    ".code64",
    "ap_trampoline64:",
    "  xor  ax, ax",
    "  mov  ss, ax",
    "  mov  ds, ax",
    "  mov  es, ax",
    "  mov  fs, ax",
    "  mov  gs, ax",
    "  mov  rsp, [stack_ptr]",
    "  mov  rax, [entry_ptr]",
    "  call rax",
    "1:",
    "  hlt",
    "  jmp 1b",
    // GDT
    ".align 4",
    "gdt_64_smp:",
    "  .quad 0x0000000000000000", // null
    "  .quad 0x00209A0000000000", // 64-bit code
    "  .quad 0x0000920000000000", // 64-bit data
    ".align 4",
    "  .word 0", // padding
    "gdt_64_ptr_smp:",
    "  .word gdt_64_ptr_smp - gdt_64_smp - 1",
    "  .long gdt_64_paddr",
    "ap_trampoline_end:",
    ".code64", // restore default for remaining file
);

extern "C" {
    fn ap_trampoline_start();
    fn ap_trampoline_end();
}

// ─── AP stacks ───────────────────────────────────────────────────────────────

/// Allocate a zeroed, page-aligned AP stack from the kernel heap and return its
/// top address. Leaked intentionally: AP stacks live for the lifetime of the CPU.
fn alloc_ap_stack() -> Option<usize> {
    use alloc::alloc::{alloc_zeroed, Layout};
    let layout = Layout::from_size_align(STACK_SIZE, PAGE_SIZE).unwrap();
    let base = unsafe { alloc_zeroed(layout) };
    if base.is_null() {
        return None;
    }
    Some(base as usize + STACK_SIZE)
}

/// Number of APs that have signalled they are running.
pub static AP_ONLINE_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Handshake flag: set by the AP currently starting once it has *latched* its
/// logical id (and stack/entry) out of the shared trampoline slots. The
/// trampoline data slots (`SLOT_LOGICAL`/`SLOT_STACK`/`SLOT_ENTRY`) live at
/// fixed physical addresses and are reused for every AP, so the BSP must not
/// overwrite them for the next AP until the current one has copied them into
/// its own registers/locals. Without this, under single-threaded TCG (where a
/// busy-waiting BSP can outrun a slow AP — the per-CPU PIT freq calibration
/// alone spins ~55 ms) the BSP would clobber `SLOT_LOGICAL` mid-flight and two
/// APs would read the *same* logical id, sharing one PercpuBlock/GS/scheduler
/// slot — silent cross-CPU memory corruption.
static AP_SLOT_CONSUMED: AtomicBool = AtomicBool::new(false);

/// Called by the starting AP (from `secondary_init`) the instant it has copied
/// its logical id out of the trampoline slot. Releases the BSP to reuse the
/// shared trampoline slots for the next AP.
pub fn ap_signal_slot_consumed() {
    AP_SLOT_CONSUMED.store(true, Ordering::Release);
}

// ─── CPU topology: dense logical id  <->  Local APIC ID ─────────────────────────
//
// Local APIC IDs are sparse (cores/threads/sockets leave gaps), so they cannot be
// used directly to index per-CPU arrays. We assign each online CPU a dense logical
// id (0..NCPU, BSP = 0). The forward map (apic -> logical) lives in `lock` so the
// lock crate and the kernel share one id space; here we keep the reverse map
// (logical -> apic) needed to direct IPIs to the right hardware APIC.

/// This machine's dense logical id <-> Local APIC id map.
///
/// The hardware ids it holds are 32-bit, not 8-bit: in x2APIC mode APIC IDs are
/// full 32-bit values and a machine with more than 255 of them (or firmware
/// that simply numbers them sparsely above 255) would alias two CPUs onto one
/// entry, sending every IPI for one of them — TLB shootdowns included — to the
/// wrong core. See [`CpuTopology`] for the rest of the contract, and for what
/// riscv and aarch64 used to get wrong about it.
static TOPOLOGY: CpuTopology = CpuTopology::new();

/// Number of logical ids assigned so far, read by `cpu_count()`.
pub(super) fn cpu_count() -> usize {
    TOPOLOGY.count()
}

/// Raw Local APIC ID of the calling CPU (x2APIC MSR, else MMIO, else CPUID).
fn raw_apic_id() -> u32 {
    lock::hardware_apic_id()
}

/// Assign the next dense logical id to `apic_id`, wiring up both the forward map
/// (apic -> logical, owned by `lock`) and the reverse map (logical -> apic).
/// Returns the assigned logical id. Must run before the target CPU executes any
/// lock-taking code.
fn register_cpu(apic_id: u32) -> Option<usize> {
    let logical = TOPOLOGY.register(apic_id)?;
    lock::set_logical_cpu_id(apic_id, logical as u8);
    Some(logical)
}

/// Undo the most recent [`register_cpu`] for `logical`, in **both** maps.
///
/// Used when an AP that had already been assigned an id turns out not to be
/// startable (no stack, never latched its trampoline slot). Leaving the id
/// registered inflates `cpu_count()` — which userspace reads through
/// `/proc/cpuinfo` and `sched_getaffinity` — with a core that will never run,
/// and leaves a `logical_to_apic` entry that invites IPIs to a dead CPU.
///
/// Both, because `register_cpu` wires both and the two callers below say in
/// their own comments that such an AP **may still wake up later**. Clearing
/// only the reverse map left that CPU in the worst of the two states: `lock`'s
/// forward map still resolved its LAPIC id to `logical`, so every kernel lock,
/// `percpu::register` and the scheduler accepted it as that CPU — while
/// `logical_to_apic(logical)` was now `None`, so **no IPI could reach it**. A
/// CPU that runs, takes locks and cannot be signalled is a shootdown initiator
/// waiting, without a timeout, for an acknowledgement that cannot come. With
/// the forward map cleared too it resolves to `lock::NO_CPU`, which every
/// guard above already refuses by name.
fn unregister_cpu(logical: usize) {
    TOPOLOGY.unregister(logical);
    // `MAX_CORE_NUM <= 64` (asserted in `cpu_topology`), so a logical id that
    // exists always fits the `u8` the forward map is keyed by.
    if logical < crate::config::MAX_CORE_NUM {
        lock::clear_logical_cpu_id(logical as u8);
    }
}

/// Called by a starting AP once its own LAPIC is fully configured: publish the
/// APIC id the hardware actually reports for this CPU.
///
/// Two earlier sources are only provisional. The BSP seeds `logical -> apic`
/// from the ACPI MADT before the AP runs, and the AP's first self-registration
/// happens while its LAPIC is still in xAPIC mode (INIT leaves every AP there
/// no matter which mode the BSP is in), so it can only see an 8-bit id. If
/// either disagrees with the truth, IPIs to this CPU — TLB shootdowns included
/// — are addressed to a core that does not exist, and the shootdown initiator
/// waits for an acknowledgement that can never come.
pub fn ap_confirm_apic_id(logical: u8) {
    let idx = logical as usize;
    if idx >= crate::config::MAX_CORE_NUM {
        return;
    }
    let actual = raw_apic_id();
    // The id this CPU really has may already belong to another logical id --
    // the MADT gave bring-up a provisional one, and if it named a core that
    // exists under a different entry the two now alias. Nothing can be undone
    // here (the hardware id is the authority, and this CPU is already running
    // as `idx`), but a second logical id answering for one core means a
    // shootdown addressed to both reaches one CPU and waits for two
    // acknowledgements, so it must not pass in silence.
    if let Some(other) = TOPOLOGY.logical_of_hw(actual) {
        if other != idx {
            crate::klog_warn!(
                "[smp] logical CPUs {} and {} both report LAPIC {:#x}: one of them is not a \
                 real CPU, and an IPI addressed to both reaches one core",
                other,
                idx,
                actual
            );
        }
    }
    if let Some(expected) = TOPOLOGY.confirm(idx, actual) {
        crate::klog_warn!(
            "[smp] logical CPU {}: expected LAPIC {:#x}, hardware reports {:#x} — \
             using the hardware id for IPI delivery",
            idx,
            expected,
            actual
        );
    }
    // Keep the `lock` crate's apic -> logical map in step, so the pre-GS
    // fallback resolves this CPU by the same id the rest of the kernel uses.
    lock::set_logical_cpu_id(actual, logical);
}

/// How many low bits of a Local APIC id name the **thread within its core**,
/// read from CPUID.
///
/// Leaf 0x1F (the V2 extended topology enumeration) first and leaf 0x0B as
/// the fallback: both enumerate levels in subleaves, each reporting the shift
/// that reaches the *next* level up and the type of the level it describes
/// (`ECX[15:8]`: 1 = SMT, 2 = core). The SMT level's shift is exactly the
/// question here. A machine that enumerates no SMT level has one thread per
/// core, which is a shift of zero and not a failure.
///
/// Leaf 0x1F is preferred because leaf 0x0B is deprecated on parts that have
/// levels 0x0B cannot name (modules, tiles, dies); where both exist they
/// agree about the SMT level, so this only matters on the newer ones.
fn measure_smt_shift() -> Option<u32> {
    use core::arch::x86_64::{__cpuid, __cpuid_count};
    // CPUID is unprivileged and has no side effects, so these are safe calls.
    // The one way they can misbehave is an unsupported leaf, which returns
    // another leaf's contents rather than faulting — hence the `max_leaf`
    // check before anything above leaf 0 is asked for.
    let max_leaf = __cpuid(0).eax;
    for leaf in [0x1Fu32, 0x0B] {
        if max_leaf < leaf {
            continue;
        }
        // Subleaf 0 of either leaf is level 0; a zero `ECX[15:8]` means
        // "invalid" and ends the enumeration. Bounded at 8 levels: the
        // hardware list is short (SMT, core, module, tile, die, package) and
        // a CPU that answered forever would hang bring-up.
        let mut any = false;
        for sub in 0..8u32 {
            let r = __cpuid_count(leaf, sub);
            let level_type = (r.ecx >> 8) & 0xff;
            if level_type == 0 {
                break;
            }
            any = true;
            if level_type == 1 {
                return Some(r.eax & 0x1f);
            }
        }
        // The leaf exists and enumerated levels, but none of them is SMT:
        // one thread per core. That is an answer, not a gap, so do not fall
        // through to the older leaf and ask again.
        if any {
            return Some(0);
        }
    }
    None
}

/// Work out this machine's SMT layout and hand the scheduler each CPU's
/// siblings, so a new task is placed on a core whose other thread is idle
/// before it is placed beside a thread that is already working.
///
/// Called once the APs are up, because a sibling mask is only as complete as
/// the registry it is read from: a CPU that has not registered yet is nobody's
/// sibling, and publishing early would leave half the machine looking like
/// single-threaded cores for the rest of the boot.
///
/// Best effort by design. A machine whose CPUID says nothing about topology,
/// or one thread per core, publishes nothing and the scheduler keeps ranking
/// placement by queue length alone, exactly as it did before.
fn publish_smt_topology() {
    let Some(shift) = measure_smt_shift() else {
        crate::klog_info!("[smp] CPUID has no topology leaf — placement stays load-only");
        return;
    };
    if !TOPOLOGY.set_smt_shift(shift) || shift == 0 {
        crate::klog_info!("[smp] one thread per core — placement stays load-only");
        return;
    }
    let mut wired = TOPOLOGY.registered_mask();
    let mut paired = 0usize;
    while wired != 0 {
        let logical = wired.trailing_zeros() as usize;
        wired &= wired - 1;
        let mask = TOPOLOGY.siblings_mask(logical);
        executor::set_smt_siblings(logical, mask);
        if mask != 0 {
            paired += 1;
        }
    }
    crate::klog_info!(
        "[smp] SMT: {} thread(s) per core, {} CPU(s) with a sibling — placement fills \
         distinct cores first",
        1usize << shift,
        paired
    );
}

/// Translate a dense logical CPU id back to its Local APIC ID (for IPI delivery).
/// Returns `None` if the logical id was never registered — callers must **not**
/// fall back to APIC 0 (that would kick the BSP by mistake).
pub(super) fn logical_to_apic(logical: usize) -> Option<u32> {
    TOPOLOGY.hw_id(logical)
}

// ─── ACPI handler ────────────────────────────────────────────────────────────

#[derive(Clone)]
struct AcpiMap;

impl AcpiHandler for AcpiMap {
    unsafe fn map_physical_region<T>(
        &self,
        physical_address: usize,
        size: usize,
    ) -> PhysicalMapping<Self, T> {
        let aligned_start = physical_address & !(PAGE_SIZE - 1);
        let aligned_end = (physical_address + size + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        PhysicalMapping::new(
            physical_address,
            NonNull::new_unchecked(phys_to_virt(physical_address) as *mut T),
            size,
            aligned_end - aligned_start,
            self.clone(),
        )
    }

    fn unmap_physical_region<T>(_region: &PhysicalMapping<Self, T>) {}
}

// ─── Timing ──────────────────────────────────────────────────────────────────

fn delay_us(us: u64) {
    // TSC ticks per microsecond ≈ CPU base frequency in MHz.
    // Apply a 4 GHz floor so the INIT→SIPI gap and AP-online wait are never
    // too short on a fast CPU where CPUID isn't available.  cpu_frequency()
    // now returns the raw CPUID value (no global floor) so we add the floor
    // here explicitly — it is safe to wait *longer* than needed, but not shorter.
    let ticks_per_us = crate::cpu::cpu_frequency().max(4000) as u64;
    let ticks = us.saturating_mul(ticks_per_us);
    let start = unsafe { core::arch::x86_64::_rdtsc() };
    while unsafe { core::arch::x86_64::_rdtsc() }.wrapping_sub(start) < ticks {
        core::hint::spin_loop();
    }
}

// ─── Public API ──────────────────────────────────────────────────────────────

/// Start all APs found in the ACPI MADT.  Called once from BSP `primary_init()`.
pub fn start_application_processors() {
    // The BSP is always logical CPU 0. Register it before anything else so its
    // apic->logical mapping is in place even on a uniprocessor (early-return) path.
    // The registry is empty here, so this cannot fail.
    let _ = register_cpu(raw_apic_id());

    // Master gate. Default **on**; `smp=off` on the cmdline forces single-core,
    // as the escape hatch for bringing a suspect machine up without a rebuild
    // (see `SMP_ENABLED`, which carries the history: this defaulted off while
    // multi-core wedged real hardware, and the cause — every CPU resolving to
    // one bogus APIC id once the LAPIC switched to x2APIC — has been fixed).
    // The BSP is already registered above, so single-core is fully functional.
    if !crate::common::ipi::smp_enabled() {
        crate::klog_warn!("[smp] AP bring-up disabled by `smp=off` — single-core");
        return;
    }

    let acpi_rsdp = KCONFIG.acpi_rsdp as usize;
    if acpi_rsdp == 0 {
        crate::klog_warn!("[smp] No ACPI RSDP — skipping AP startup; booting single-core");
        return;
    }

    let mut ap_lapic_ids = match enumerate_aps(acpi_rsdp) {
        Some(ids) => ids,
        None => return,
    };

    if ap_lapic_ids.is_empty() {
        crate::klog_warn!("[smp] no application processors in ACPI MADT; booting single-core");
        return;
    }

    // `smp=<N>` ceiling. The BSP is already registered, so the ceiling on APs
    // is one less than the CPU count asked for; `smp=1` reaches zero here and
    // is the same single-core boot `smp=off` gives, by the same route.
    //
    // The tail is what gets dropped, not a selection: see `smp_max_cpus`. The
    // dropped APs are never INIT/SIPI'd at all, so they stay in the firmware's
    // wait-for-SIPI state — they take no tick, enter no executor loop, and
    // cost nothing. That is the point of the knob: on an emulator every vCPU
    // that is brought up is a host thread taking its own 250 Hz tick.
    let max_aps = crate::common::ipi::smp_max_aps();
    if ap_lapic_ids.len() > max_aps {
        crate::klog_info!(
            "[smp] {} AP(s) in the MADT, starting {} (smp={})",
            ap_lapic_ids.len(),
            max_aps,
            max_aps + 1
        );
        ap_lapic_ids.truncate(max_aps);
    }
    if ap_lapic_ids.is_empty() {
        crate::klog_warn!("[smp] AP bring-up capped at one CPU — single-core");
        return;
    }

    crate::klog_info!(
        "[smp] starting {} AP(s), LAPIC IDs: {:?}",
        ap_lapic_ids.len(),
        ap_lapic_ids
    );

    // Identity-map 0x6000..0x8000 so the trampoline can run after enabling paging.
    {
        use crate::vm::GenericPageTable;
        let mut pt = crate::vm::PageTable::from_current();
        let flags = MMUFlags::READ
            | MMUFlags::WRITE
            | MMUFlags::EXECUTE
            | MMUFlags::from_bits_truncate(CachePolicy::Cached as usize);
        if let Err(e) = pt.map_cont(TRAMPOLINE_PADDR, PAGE_SIZE * 2, TRAMPOLINE_PADDR, flags) {
            // `AlreadyMapped` is not necessarily fatal: on hardware whose boot
            // page tables cover low memory (rboot's physmap uses 2 MiB pages
            // there, so VA 0x6000 sits inside a live huge page), the mapping we
            // were about to create can already exist. What the trampoline needs
            // is only that these two pages translate to THEMSELVES (identity)
            // and are executable — verify that per page, upgrading flags in
            // place when EXEC/READ is missing, and reuse the mapping. Aborting
            // here cost every AP: the machine silently booted single-core
            // (observed on the RTX desktop as libinput's "your system is too
            // slow" — llvmpipe was rendering on one CPU).
            let need = MMUFlags::READ | MMUFlags::EXECUTE;
            let mut salvaged = matches!(e, crate::vm::PagingError::AlreadyMapped);
            if salvaged {
                for va in [TRAMPOLINE_PADDR, TRAMPOLINE_PADDR + PAGE_SIZE] {
                    match pt.query(va) {
                        Ok((pa, f, _)) if pa == va => {
                            if !f.contains(need) && pt.update(va, None, Some(flags)).is_err() {
                                salvaged = false;
                                break;
                            }
                        }
                        _ => {
                            salvaged = false;
                            break;
                        }
                    }
                }
            }
            if salvaged {
                crate::klog_info!(
                    "[smp] trampoline 0x6000..0x8000 already identity-mapped — reusing it"
                );
            } else {
                crate::klog_warn!(
                    "[smp] identity-map 0x6000 failed: {:?} — aborting AP startup \
                     (SIPI would triple-fault)",
                    e
                );
                core::mem::forget(pt);
                return;
            }
        }
        core::mem::forget(pt);
    }

    // Copy trampoline to physical 0x6000.
    if !unsafe { install_trampoline() } {
        return;
    }

    // Write BSP's CR3 and entry function. 32-bit trampoline loads CR3 before
    // long mode, so the PML4 physical address must fit in u32 (< 4 GiB).
    let cr3_phys = unsafe { cr3() } as u64;
    if cr3_phys > u32::MAX as u64 {
        crate::klog_warn!(
            "[smp] BSP CR3 {:#x} above 4GiB — AP trampoline cannot load it; \
             aborting AP startup",
            cr3_phys
        );
        return;
    }
    unsafe {
        (phys_to_virt(SLOT_CR3) as *mut u32).write_volatile(cr3_phys as u32);
        (phys_to_virt(SLOT_ENTRY) as *mut usize).write_volatile(KCONFIG.ap_fn as usize);
    }
    // Publish trampoline + slots before SIPI.
    core::sync::atomic::fence(Ordering::SeqCst);

    // Bring every AP up *concurrently*: send each one's INIT/SIPI and wait only
    // for it to latch its trampoline slot (the one hard serialization point — the
    // slots are shared and reused), then immediately move to the next AP. We
    // deliberately do NOT wait for each AP to finish its per-CPU init before
    // starting the next, for two reasons:
    //
    //   * It is safe. The two cross-AP hazards that once forced serialization are
    //     gone structurally — the AP-boot logical-id override is keyed by hardware
    //     APIC id (kernel-sync `AP_BOOT_LOGICAL`), and the GDT-extend step takes
    //     `GDT_EXTEND_LOCK`, so concurrent `init_ap`s no longer race.
    //
    //   * Serial per-AP online waits are pathological under single-threaded QEMU
    //     TCG. The BSP's online wait is an rdtsc busy-spin that competes with the
    //     very AP it is waiting on for the single host thread, so that AP's ~50 ms
    //     of real init dilates to ~10 s — it was seen coming online *68 ms* after
    //     a 10 s cap, and the old code then aborted every remaining AP (booting
    //     2 of 4 cores). Launching them together lets them race to online in one
    //     shared window instead of paying that tax once per AP.
    let mut latched = 0usize;
    for (idx, &lapic_id) in ap_lapic_ids.iter().enumerate() {
        if idx >= MAX_APS {
            crate::klog_warn!(
                "[smp] Too many APs (max {}), skipping LAPIC {}",
                MAX_APS,
                lapic_id
            );
            break;
        }

        // A LAPIC id this machine already has a logical id for is not an AP
        // waiting to be launched. It is a CPU that is already running, and the
        // first candidate is the one executing this loop: the `acpi` crate
        // picks the boot processor out of the MADT by *order* -- the first
        // Local APIC entry it reads -- and never compares it against the id of
        // the CPU actually running, so on a machine whose firmware does not
        // list the boot core first, this list contains the BSP's own LAPIC id.
        // Firmware that lists one core twice lands here too.
        //
        // Starting it meant `send_init_ipi` at the boot processor's own LAPIC,
        // in the middle of bring-up, plus a second `set_logical_cpu_id` for a
        // CPU already running under the first -- which splits `lock`'s idea of
        // who this CPU is from the per-CPU block it is bound to, the exact
        // split that makes `pop_off` panic on a lock it is told it does not
        // hold. `continue`, not `break`: one bogus entry is no reason to lose
        // every core listed after it.
        if let Some(known) = TOPOLOGY.logical_of_hw(lapic_id) {
            crate::klog_warn!(
                "[smp] the MADT lists LAPIC {} as an AP but it is already logical CPU {} \
                 -- skipping it rather than sending INIT to a running CPU",
                lapic_id,
                known
            );
            continue;
        }

        // Assign this AP its dense logical id *before* it starts running, so the
        // very first lock it takes resolves to the right per-CPU slot.
        let Some(logical) = register_cpu(lapic_id) else {
            // More CPUs than the per-CPU tables hold. `MAX_APS` above already
            // caps the ACPI list, so this is firmware reporting more than we
            // asked about; boot with the cores we have rather than panicking
            // the machine on the BSP mid-bring-up.
            crate::klog_warn!(
                "[smp] no logical id left for LAPIC {} (max {}), skipping the rest",
                lapic_id,
                crate::config::MAX_CORE_NUM
            );
            break;
        };

        let stack_top = match alloc_ap_stack() {
            Some(top) => top,
            None => {
                crate::klog_warn!("[smp] failed to allocate stack for LAPIC {}", lapic_id);
                unregister_cpu(logical);
                break;
            }
        };
        // Arm the slot-consumed handshake *before* publishing this AP's slots
        // and sending the SIPI, so we can't miss an early ack.
        AP_SLOT_CONSUMED.store(false, Ordering::Release);
        unsafe { (phys_to_virt(SLOT_STACK) as *mut usize).write_volatile(stack_top) };
        unsafe {
            (phys_to_virt(SLOT_LOGICAL) as *mut u8).write_volatile(logical as u8);
        }

        crate::klog_info!(
            "[smp] Starting AP LAPIC {} (logical CPU {}) stack={:#x}",
            lapic_id,
            logical,
            stack_top
        );

        // INIT IPI → wait 10 ms → SIPI × 2
        zcore_drivers::irq::x86::Apic::send_init_ipi(lapic_id);
        delay_us(10_000);
        zcore_drivers::irq::x86::Apic::send_sipi(SIPI_VECTOR, lapic_id);
        delay_us(200);
        zcore_drivers::irq::x86::Apic::send_sipi(SIPI_VECTOR, lapic_id);
        delay_us(200);

        // CRITICAL: wait for this AP to *latch* its logical id out of the shared
        // trampoline slots before we reuse them for the next AP. The AP signals
        // this very early (right after copying the slot, before its slow per-CPU
        // init), so this is quick in the common case; the long cap only guards
        // against an AP that never started. Reusing the slots early makes two
        // APs share a logical id and silently corrupt each other's per-CPU state.
        let mut consumed = false;
        for _ in 0..2_000 {
            if AP_SLOT_CONSUMED.load(Ordering::Acquire) {
                consumed = true;
                break;
            }
            delay_us(1_000);
        }
        if !consumed {
            crate::klog_warn!(
                "[smp] AP LAPIC {} (logical {}) never latched its slot — skipping rest",
                lapic_id,
                logical
            );
            // Give the id back. This AP never executed an instruction, and an
            // id left registered for it is not cosmetic: `cpu_count()` is what
            // userspace reads through `/proc/cpuinfo` and `sched_getaffinity`,
            // and `logical_to_apic` would keep reporting the dead core as a
            // reachable IPI destination — so a shootdown addressed to it is
            // delivered into the void while its initiator waits, without a
            // timeout, for an acknowledgement that cannot come. The
            // no-stack path above already did this; this one, which is the
            // case `unregister_cpu`'s own doc comment names first, did not.
            unregister_cpu(logical);
            // The AP never picked up its slot; do not start more APs, as the
            // dead AP may still wake up later and read whatever we write next.
            break;
        }
        latched += 1;
    }

    // One best-effort barrier for *all* the APs we launched, instead of one per
    // AP. Each AP increments `AP_ONLINE_COUNT` (and marks itself in the online
    // bitmask) at the end of `secondary_init`, before it parks waiting for the
    // kernel to release it. Give them a bounded window to get there so the online
    // set is populated before cross-CPU TLB shootdowns can begin — but do not
    // block boot on it: the IPI and scheduler layers already tolerate an AP that
    // joins later (shootdowns only ever target CPUs already marked online, and a
    // not-yet-online AP holds no user TLB entries), so a straggler under
    // single-threaded TCG finishes coming online during the disk/init I/O that
    // follows, which naturally yields it the host thread.
    for _ in 0..AP_ONLINE_WAIT_MS {
        if AP_ONLINE_COUNT.load(Ordering::Acquire) >= latched {
            break;
        }
        delay_us(1_000);
    }

    // Every AP that is coming has registered by now, so the sibling masks
    // this publishes are the whole machine's.
    publish_smt_topology();

    let online = AP_ONLINE_COUNT.load(Ordering::Acquire);
    crate::klog_info!(
        "[smp] done — {}/{} AP(s) online, {} CPU(s) total (launched {})",
        online,
        ap_lapic_ids.len(),
        online + 1,
        latched
    );
}

/// Called by each AP from `secondary_init()` to announce it is running.
pub fn ap_signal_online() {
    // Mark this AP online so cross-CPU TLB shootdowns wait for it (and only
    // CPUs that actually came up — partial bring-up must not hang the waiter).
    if !crate::common::ipi::admit_online(super::cpu::cpu_id() as usize) {
        // No IPI can reach this CPU, so no shootdown could: it must never run
        // a thread. Parked before it held a user translation (VM/TLB-001).
        loop {
            unsafe { core::arch::asm!("cli", "hlt", options(nomem, nostack)) };
        }
    }
    AP_ONLINE_COUNT.fetch_add(1, Ordering::Release);
}

/// Dense logical CPU id written by the BSP for the AP currently being started.
pub fn ap_trampoline_logical_id() -> u8 {
    unsafe { (phys_to_virt(SLOT_LOGICAL) as *const u8).read_volatile() }
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

/// Copy the trampoline blob to its fixed physical page.
///
/// Returns whether it fits. The blob's length is a link-time quantity, so no
/// assertion above can speak for it, and an unbounded copy here would write
/// the code straight over the slots the BSP fills in next — and then off the
/// end of the two identity-mapped pages. A blob that outgrows its room is a
/// reason to boot single-core and say so, not to corrupt the page and send a
/// SIPI into it.
unsafe fn install_trampoline() -> bool {
    let src = ap_trampoline_start as *const u8;
    let end = ap_trampoline_end as *const u8;
    let len = end.offset_from(src) as usize;
    if len > TRAMPOLINE_CODE_ROOM {
        crate::klog_warn!(
            "[smp] trampoline is {} bytes but only {} fit below the data slots \
             at {:#x} — aborting AP startup rather than overwriting them",
            len,
            TRAMPOLINE_CODE_ROOM,
            LOWEST_SLOT,
        );
        return false;
    }
    let dst = phys_to_virt(TRAMPOLINE_PADDR) as *mut u8;
    core::ptr::copy_nonoverlapping(src, dst, len);
    true
}

fn enumerate_aps(acpi_rsdp: usize) -> Option<Vec<u32>> {
    let tables = match unsafe { AcpiTables::from_rsdp(AcpiMap, acpi_rsdp) } {
        Ok(t) => t,
        Err(e) => {
            crate::klog_warn!("[smp] ACPI parse failed: {:?}", e);
            return None;
        }
    };

    let info = match tables.platform_info() {
        Ok(i) => i,
        Err(e) => {
            crate::klog_warn!("[smp] ACPI platform_info failed: {:?}", e);
            return None;
        }
    };

    let proc_info = match info.processor_info {
        Some(p) => p,
        None => {
            crate::klog_warn!("[smp] ACPI: no processor info in MADT");
            return None;
        }
    };

    // Every listed processor, the one the parser called the BSP included: it
    // takes the first enabled entry, and the MADT cannot say which CPU is
    // running this code. Ours is the one whose APIC id we read off the
    // hardware, wherever firmware put it in the list.
    use acpi::platform::ProcessorState;
    let cpus = core::iter::once(&proc_info.boot_processor)
        .chain(proc_info.application_processors.iter())
        .map(|p| (p.local_apic_id, p.state != ProcessorState::Disabled));
    let ids = crate::common::cpu_topology::startable_aps(cpus, raw_apic_id());

    Some(ids)
}

pub(super) fn start() {
    start_application_processors();
}
