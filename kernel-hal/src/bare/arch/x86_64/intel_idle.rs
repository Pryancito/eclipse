//! x86_64 side of `cpuidle`: read the CPU into [`CpuFacts`], let
//! [`crate::common::intel_idle::probe`] pick the driver (`intel_idle` or
//! `acpi_idle`), register it with the core, set every CPU's MSRs as
//! `intel_idle_cpu_init` does, and enter the state a governor picked.

use core::arch::x86_64::__cpuid;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use x86_64::registers::model_specific::Msr;

use crate::common::cpu_power;
use crate::common::cpuidle::{self, BootOptions, Entry, IdleOverride, Selection};
use crate::common::intel_idle::{
    self, CpuFacts, Probe, MSR_IA32_FEAT_CTL, MSR_IA32_POWER_CTL, MSR_PKG_CST_CONFIG_CONTROL,
};

/// The probe's result, decided once on the boot CPU.
static PROBE: spin::Once<Probe> = spin::Once::new();
/// `idle=poll`: idle CPUs spin instead of halting.
static IDLE_POLL: AtomicBool = AtomicBool::new(false);
/// `X86_BUG_CLFLUSH_MONITOR` on this machine.
static CLFLUSH_MONITOR: AtomicBool = AtomicBool::new(false);

/// Interrupts taken by each CPU while it idles: `POLL` stops spinning when
/// its count moves (the wake IPI or any device interrupt).
static IDLE_IRQS: [AtomicU64; crate::config::MAX_CORE_NUM] =
    [const { AtomicU64::new(0) }; crate::config::MAX_CORE_NUM];

/// A cacheline idle CPUs arm MONITOR on. Never written: only interrupts end
/// an MWAIT here (the wake of an idle CPU is always an IPI).
#[repr(align(64))]
struct MonitorLine([u64; 8]);
static MONITOR_LINE: MonitorLine = MonitorLine([0; 8]);

fn facts() -> CpuFacts {
    let leaf0 = __cpuid(0);
    let intel = leaf0.ebx == 0x756e_6547 && leaf0.edx == 0x4965_6e69 && leaf0.ecx == 0x6c65_746e;
    let leaf1 = __cpuid(1);
    let family = cpu_power::cpu_family(leaf1.eax);
    let mut model = (leaf1.eax >> 4) & 0xf;
    if family == 6 || family == 15 {
        model |= ((leaf1.eax >> 16) & 0xf) << 4;
    }
    let max_leaf = leaf0.eax;
    let (leaf5_ecx, mwait_substates) = if max_leaf >= 5 {
        let l5 = __cpuid(5);
        (l5.ecx, l5.edx)
    } else {
        (0, 0)
    };
    let arat = max_leaf >= 6 && __cpuid(6).eax & (1 << 2) != 0;
    let nonstop_tsc =
        __cpuid(0x8000_0000).eax >= 0x8000_0007 && __cpuid(0x8000_0007).edx & (1 << 8) != 0;
    let hypervisor = leaf1.ecx & (1 << 31) != 0;
    let bare_intel = intel && !hypervisor;
    // MSRs only on the bare-metal Intel parts whose tables read them.
    let pkg_cst_config = if bare_intel && intel_idle::needs_pkg_cst_config(family, model) {
        Some(unsafe { Msr::new(MSR_PKG_CST_CONFIG_CONTROL).read() })
    } else {
        None
    };
    let sgx = max_leaf >= 7 && __cpuid(7).ebx & (1 << 2) != 0;
    let sgx_enabled = bare_intel
        && sgx
        && family == 6
        && model == 0x5e
        && unsafe { Msr::new(MSR_IA32_FEAT_CTL).read() } & (1 << 18) != 0;
    CpuFacts {
        intel,
        hypervisor,
        family,
        model,
        mwait: leaf1.ecx & (1 << 3) != 0,
        leaf5_ecx,
        mwait_substates,
        arat,
        nonstop_tsc,
        pkg_cst_config,
        sgx_enabled,
    }
}

/// `intel_idle_init` on the first call, `intel_idle_cpu_init` on every CPU.
/// Runs on each CPU after `power::init`.
pub(super) fn init_cpu() {
    let p = PROBE.call_once(|| {
        let cmdline = super::cmdline();
        let o = BootOptions::parse(&cmdline);
        let f = facts();
        IDLE_POLL.store(o.idle == IdleOverride::Poll, Ordering::Relaxed);
        CLFLUSH_MONITOR.store(
            f.intel && intel_idle::clflush_before_monitor(f.family, f.model),
            Ordering::Relaxed,
        );
        let p = intel_idle::probe(&f, &o);
        for n in &p.notes {
            warn!("{}", n);
        }
        if let Some(d) = &p.driver {
            let d = cpuidle::register_driver(d.clone());
            if let Some(g) = o.governor {
                cpuidle::set_governor(g);
            }
            warn!(
                "cpuidle: driver {}, governor {}, states: {}",
                d.name,
                cpuidle::governor().name(),
                d.states
                    .iter()
                    .map(|s| alloc::format!(
                        "{} ({}/{} us)",
                        s.name,
                        s.exit_latency_ns / 1000,
                        s.target_residency_ns / 1000
                    ))
                    .collect::<alloc::vec::Vec<_>>()
                    .join(", ")
            );
        }
        p
    });
    if p.driver.is_none() {
        return;
    }
    let (auto_demotion, no_c1e) = p.cpu_setup();
    unsafe {
        if auto_demotion != 0 {
            // `auto_demotion_disable`.
            let mut m = Msr::new(MSR_PKG_CST_CONFIG_CONTROL);
            let v = m.read();
            if v & auto_demotion != 0 {
                m.write(v & !auto_demotion);
            }
        }
        if no_c1e {
            // `c1e_promotion_disable`.
            let mut m = Msr::new(MSR_IA32_POWER_CTL);
            let v = m.read();
            if v & 0x2 != 0 {
                m.write(v & !0x2);
            }
        }
    }
    cpuidle::register_cpu(super::cpu::cpu_id() as usize);
}

/// `idle=poll`.
pub(super) fn idle_poll() -> bool {
    IDLE_POLL.load(Ordering::Relaxed)
}

/// Called from the interrupt entry when it interrupts an idle CPU.
#[inline]
pub(super) fn note_idle_irq() {
    let cpu = super::cpu::cpu_id() as usize;
    if let Some(c) = IDLE_IRQS.get(cpu) {
        c.fetch_add(1, Ordering::Relaxed);
    }
}

/// What came out of one idle period.
pub(super) struct Exit {
    /// When the CPU left the state (before taking the interrupt that woke
    /// it, for the states entered with interrupts off).
    pub end_ns: u64,
    /// `POLL` ran out its limit.
    pub poll_time_limit: bool,
}

#[inline]
fn now_ns() -> u64 {
    crate::hal_fn::timer::timer_now().as_nanos() as u64
}

fn seal_on(seal: Option<usize>) {
    if let Some(anchor) = seal {
        super::trap::idle_stack_seal(anchor);
    }
}

fn seal_off(seal: Option<usize>) {
    if seal.is_some() {
        super::trap::idle_stack_unseal();
    }
}

/// Spin with interrupts on, `poll_idle`: until an interrupt comes in or the
/// limit passes. Returns with interrupts off.
fn poll_idle(cpu: usize, limit_ns: u64, seal: Option<usize>) -> Exit {
    use x86_64::instructions::interrupts;
    let start = now_ns();
    let seen = IDLE_IRQS.get(cpu).map_or(0, |c| c.load(Ordering::Relaxed));
    seal_on(seal);
    interrupts::enable();
    let mut poll_time_limit = false;
    loop {
        // `POLL_IDLE_RELAX_COUNT`: look at the clock every 200 pauses.
        for _ in 0..200 {
            core::hint::spin_loop();
        }
        if IDLE_IRQS.get(cpu).map_or(0, |c| c.load(Ordering::Relaxed)) != seen {
            break;
        }
        if now_ns().saturating_sub(start) > limit_ns {
            poll_time_limit = true;
            break;
        }
    }
    interrupts::disable();
    seal_off(seal);
    Exit {
        end_ns: now_ns(),
        poll_time_limit,
    }
}

/// `mwait_idle_with_hints`. With `irq_enable` the interrupt is taken inside
/// (`sti; mwait`); otherwise MWAIT breaks on it with interrupts still off
/// (ECX bit 0), the end time is read, and then it is taken. Either way it is
/// taken inside the seal, as it was under `sti; hlt`.
fn mwait_idle(hint: u8, irq_enable: bool, seal: Option<usize>) -> Exit {
    use x86_64::instructions::interrupts;
    let addr = &MONITOR_LINE as *const _ as usize;
    let end_ns;
    unsafe {
        if CLFLUSH_MONITOR.load(Ordering::Relaxed) {
            core::arch::asm!("mfence", "clflush [{0}]", "mfence", in(reg) addr, options(nostack));
        }
        seal_on(seal);
        core::arch::asm!("monitor", in("rax") addr, in("rcx") 0, in("rdx") 0, options(nostack, preserves_flags));
        if irq_enable {
            core::arch::asm!("sti; mwait", in("rax") hint as usize, in("rcx") 0, options(nostack));
            interrupts::disable();
            end_ns = now_ns();
        } else {
            core::arch::asm!("mwait", in("rax") hint as usize, in("rcx") 1, options(nostack));
            end_ns = now_ns();
            interrupts::enable();
            interrupts::disable();
        }
    }
    seal_off(seal);
    Exit {
        end_ns,
        poll_time_limit: false,
    }
}

/// `sti; hlt`: the interrupt is taken inside. Returns with interrupts off.
pub(super) fn halt_sealed(seal: Option<usize>) -> Exit {
    seal_on(seal);
    x86_64::instructions::interrupts::enable_and_hlt();
    x86_64::instructions::interrupts::disable();
    seal_off(seal);
    Exit {
        end_ns: now_ns(),
        poll_time_limit: false,
    }
}

/// Enter `sel` with interrupts off; returns with interrupts off and the
/// waking interrupt taken.
pub(super) fn enter(cpu: usize, sel: &Selection, seal: Option<usize>) -> Exit {
    match sel.state.entry {
        Entry::Poll => poll_idle(cpu, sel.poll_limit_ns, seal),
        Entry::Halt => halt_sealed(seal),
        Entry::Mwait { hint } => {
            mwait_idle(hint, sel.state.flags & cpuidle::flag::IRQ_ENABLE != 0, seal)
        }
    }
}
