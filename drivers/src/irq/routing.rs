//! Which CPUs a shared device interrupt is delivered to.
//!
//! Every interrupt controller this kernel drives used to deliver every device
//! interrupt to one CPU: the GICv2 distributor had each SPI's `GICD_ITARGETSR`
//! byte set to CPU interface 0 at boot and never touched again, the PLIC
//! enabled a source on whichever hart happened to call `unmask` (the boot hart,
//! for everything enabled during bring-up), and x86 programs the boot
//! processor's APIC id into every redirection entry and MSI address. A boot CPU
//! that stops taking interrupts -- masked in a long critical section, spinning
//! on a lock, or wedged -- then took the console and every device down with it,
//! while the other CPUs stood idle; and every device interrupt queued behind
//! that one CPU's other work.
//!
//! The policy is one of three, chosen with `irq_routing=` on the command line
//! (see [`parse`]); the controllers turn it into their own register format with
//! [`targets`], which is pure and tested here.
//!
//! * [`IrqRouting::Spread`], the default: each shared interrupt goes to **one**
//!   online CPU, chosen round robin by interrupt number, so the load spreads
//!   and each device's handler stays cache-warm on one core -- what Linux ends
//!   up with after `irqbalance`. An interrupt that has been asked to reach
//!   every CPU ([`IrqScheme::route_to_every_cpu`], used for the console UART)
//!   goes to all of them, so the console keeps working while any one CPU is
//!   stuck.
//! * [`IrqRouting::All`]: every shared interrupt to every online CPU. On a GIC
//!   that is the 1-of-N model (one CPU acknowledges, the rest read a spurious
//!   id), on a PLIC every hart races for the claim. Most robust, more wakeups.
//!   Not the default because QEMU's GICv2 (8.2) does not model 1-of-N: a
//!   level SPI with several targets is pending, and taken, on each of them,
//!   so a handler can run on two CPUs for one interrupt (`/proc/interrupts`
//!   shows one virtio interrupt counted on three CPUs at once). The handlers
//!   cope -- they find nothing to do -- but it is wasted work. The console's
//!   interrupt pays that under `spread` too, deliberately: its handler is a
//!   few register reads, and it is the one that must survive a stuck CPU.
//! * [`IrqRouting::Boot`]: everything to the boot CPU, which is what this
//!   kernel did before. The escape hatch for hardware where the other two
//!   misbehave.
//!
//! [`IrqScheme::route_to_every_cpu`]: crate::scheme::IrqScheme::route_to_every_cpu

use core::sync::atomic::{AtomicU8, Ordering};

/// How shared device interrupts are spread across CPUs. See the module docs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum IrqRouting {
    /// Everything to the boot CPU (the old behaviour).
    Boot = 0,
    /// Each interrupt to one online CPU, round robin; those asked to reach
    /// every CPU, to all of them.
    Spread = 1,
    /// Every interrupt to every online CPU.
    All = 2,
}

static ROUTING: AtomicU8 = AtomicU8::new(IrqRouting::Spread as u8);

/// Set the policy. Called once from the boot path, before the interrupt
/// controller is brought up; a controller reads it whenever it (re)computes a
/// route.
pub fn set_routing(r: IrqRouting) {
    ROUTING.store(r as u8, Ordering::Relaxed);
}

/// The policy in force.
pub fn routing() -> IrqRouting {
    match ROUTING.load(Ordering::Relaxed) {
        0 => IrqRouting::Boot,
        2 => IrqRouting::All,
        _ => IrqRouting::Spread,
    }
}

/// The value of `irq_routing=`: `spread`, `all`, or `boot` (`cpu0` and `off`
/// say the same). `None` for anything else, which leaves the default.
pub fn parse(v: &str) -> Option<IrqRouting> {
    match v.trim().to_ascii_lowercase().as_str() {
        "spread" | "balance" | "on" => Some(IrqRouting::Spread),
        "all" | "any" | "broadcast" => Some(IrqRouting::All),
        "boot" | "cpu0" | "off" | "bsp" => Some(IrqRouting::Boot),
        _ => None,
    }
}

impl IrqRouting {
    /// The name `parse` reads back, for log lines.
    pub fn name(self) -> &'static str {
        match self {
            IrqRouting::Boot => "boot",
            IrqRouting::Spread => "spread",
            IrqRouting::All => "all",
        }
    }
}

/// The set of CPUs (as a bit mask in the controller's own numbering) that
/// interrupt `irq` should be delivered to.
///
/// `online` is the CPUs that have brought their half of the controller up,
/// `boot` the boot CPU's bit. `everywhere` says the interrupt has been asked to
/// reach every CPU. Never empty: with nothing online yet -- or a `boot` that
/// is itself zero, on a controller that cannot say who it is -- it falls back
/// to `boot`, then to bit 0.
pub fn targets(policy: IrqRouting, irq: usize, online: u64, boot: u64, everywhere: bool) -> u64 {
    let boot = if boot != 0 { boot } else { 1 };
    if online == 0 {
        return boot;
    }
    match policy {
        IrqRouting::Boot => boot,
        IrqRouting::All => online,
        IrqRouting::Spread if everywhere => online,
        IrqRouting::Spread => nth_bit(online, irq % online.count_ones() as usize),
    }
}

/// The `n`th set bit of `mask`, alone. `mask` has more than `n` bits set.
fn nth_bit(mut mask: u64, n: usize) -> u64 {
    for _ in 0..n {
        mask &= mask - 1;
    }
    mask & mask.wrapping_neg()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_policy_is_the_old_behaviour() {
        for irq in 32..100 {
            assert_eq!(targets(IrqRouting::Boot, irq, 0b1111, 0b0001, false), 1);
            assert_eq!(targets(IrqRouting::Boot, irq, 0b1111, 0b0001, true), 1);
        }
    }

    #[test]
    fn all_policy_is_every_online_cpu() {
        assert_eq!(targets(IrqRouting::All, 48, 0b1011, 1, false), 0b1011);
    }

    #[test]
    fn spread_gives_each_interrupt_exactly_one_online_cpu_and_uses_them_all() {
        let online = 0b1011_0110u64;
        let mut seen = 0u64;
        for irq in 32..96 {
            let t = targets(IrqRouting::Spread, irq, online, 0b10, false);
            assert_eq!(t.count_ones(), 1, "irq {irq}: {t:#b}");
            assert_eq!(t & !online, 0, "irq {irq} sent to an offline cpu");
            seen |= t;
        }
        assert_eq!(seen, online, "some online cpu got nothing");
    }

    #[test]
    fn spread_is_round_robin_by_number() {
        // Four CPUs: consecutive ids land on consecutive CPUs.
        let t: alloc::vec::Vec<u64> = (36..40)
            .map(|irq| targets(IrqRouting::Spread, irq, 0b1111, 1, false))
            .collect();
        assert_eq!(t, [0b0001, 0b0010, 0b0100, 0b1000]);
    }

    #[test]
    fn an_interrupt_asked_to_reach_every_cpu_does_under_spread() {
        assert_eq!(targets(IrqRouting::Spread, 33, 0b1111, 1, true), 0b1111);
    }

    #[test]
    fn nothing_online_yet_means_the_boot_cpu() {
        for p in [IrqRouting::Boot, IrqRouting::Spread, IrqRouting::All] {
            assert_eq!(targets(p, 40, 0, 0b100, false), 0b100);
            // A controller that cannot name the boot CPU: still never empty.
            assert_eq!(targets(p, 40, 0, 0, true), 1);
        }
    }

    #[test]
    fn one_cpu_online_is_that_cpu_for_every_policy() {
        for p in [IrqRouting::Boot, IrqRouting::Spread, IrqRouting::All] {
            for irq in 32..64 {
                assert_eq!(targets(p, irq, 0b1, 0b1, false), 1);
            }
        }
    }

    #[test]
    fn the_switch_spells_its_three_values() {
        assert_eq!(parse("spread"), Some(IrqRouting::Spread));
        assert_eq!(parse("ALL"), Some(IrqRouting::All));
        assert_eq!(parse("boot"), Some(IrqRouting::Boot));
        assert_eq!(parse("cpu0"), Some(IrqRouting::Boot));
        assert_eq!(parse(""), None);
        assert_eq!(parse("sideways"), None);
        for p in [IrqRouting::Boot, IrqRouting::Spread, IrqRouting::All] {
            assert_eq!(parse(p.name()), Some(p));
        }
    }
}
