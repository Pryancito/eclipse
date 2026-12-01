use core::ops::Range;

use crate::io::{Io, Mmio};
use crate::irq::routing::{self, IrqRouting};
use crate::prelude::IrqHandler;
use crate::scheme::{IrqScheme, Scheme};
use crate::sync::Mutex;
use crate::utils::{bounded_drain, run_irq_handler, DRAIN_BURST};
use crate::{utils::IrqManager, DeviceError, DeviceResult};
use cfg_if::cfg_if;
#[cfg(not(any(target_arch = "riscv32", target_arch = "riscv64")))]
use core::sync::atomic::{AtomicU8, Ordering};

const IRQ_RANGE: Range<usize> = 1..1024;

const PLIC_PRIORITY_BASE: usize = 0x0;
cfg_if! {
    if #[cfg(feature = "fu740")] {
        const PLIC_ENABLE_BASE: usize = 0x2000;
        const PLIC_CONTEXT_BASE: usize = 0x20_0000;
    } else {
        const PLIC_ENABLE_BASE: usize = 0x2080;
        const PLIC_CONTEXT_BASE: usize = 0x20_1000;
    }
}
const PLIC_CONTEXT_THRESHOLD: usize = 0x0;
const PLIC_CONTEXT_CLAIM: usize = 0x4 / core::mem::size_of::<u32>();

const PLIC_ENABLE_HART_OFFSET: usize = 0x100 / core::mem::size_of::<u32>();
// There is no per-hart stride for the priority array: a source's priority is one
// number for the whole machine. There used to be a `PLIC_PRIORITY_HART_OFFSET`
// here, and its only use was `set_threshold` reaching a *context* register with
// it -- right by accident, because the two numbers are equal. Gone, so the
// mistake cannot be made again.
const PLIC_CONTEXT_CLAIM_HART_OFFSET: usize = 0x2000 / core::mem::size_of::<u32>();

struct PlicUnlocked {
    priority_base: &'static mut Mmio<u32>,
    enable_base: &'static mut Mmio<u32>,
    context_base: &'static mut Mmio<u32>,
    manager: IrqManager<1024>,
    /// Sources something has unmasked and not masked since. The enable bits
    /// in the PLIC are per hart and say where a source is *routed*; this is
    /// whether it is on at all.
    enabled: [u32; 1024 / 32],
    /// Sources asked to reach every hart (`route_to_every_cpu`).
    everywhere: [u32; 1024 / 32],
    /// The raw hart id of each hart that has been through `init_hart`, by
    /// *slot*: slot 0 is the first to come up (the boot hart), slot 1 the
    /// next, and so on. Routing sets are masks of slots, not of hart ids:
    /// RISC-V hart ids may be sparse (`kernel-hal`'s `cpu.rs` maps them to
    /// dense ids for the same reason), and a mask of raw ids could not name a
    /// hart past 63 at all -- a boot hart numbered 64 was never routed to,
    /// and every source fell back to hart 0's context.
    harts: [u8; 64],
    /// How many slots of `harts` are filled.
    nharts: usize,
    /// The slots that are online: what a source may be routed to.
    online: u64,
    /// The boot hart's slot bit, which `irq_routing=boot` sends everything to.
    boot: u64,
    /// `irq_routing=`, as it was when the controller was built.
    policy: IrqRouting,
}

fn bit_of(map: &[u32; 1024 / 32], irq: usize) -> bool {
    map[irq / 32] & (1 << (irq % 32)) != 0
}

fn set_bit(map: &mut [u32; 1024 / 32], irq: usize, on: bool) {
    if on {
        map[irq / 32] |= 1 << (irq % 32);
    } else {
        map[irq / 32] &= !(1 << (irq % 32));
    }
}

pub struct Plic {
    inner: Mutex<PlicUnlocked>,
}

impl PlicUnlocked {
    /// Turn a source on or off, on every hart it is routed to.
    ///
    /// This used to set or clear the bit of the *calling* hart only. So a
    /// source went wherever it was last unmasked from -- the boot hart for
    /// everything enabled during bring-up, hart 1 for a userspace driver's
    /// line acknowledged from hart 1 -- and a mask from any other hart left it
    /// enabled where it was, delivering into a handler that had asked for
    /// silence. Now the route is `irq_routing=`'s, and on and off are one
    /// state that every hart's bit follows.
    fn toggle(&mut self, irq_num: usize, enable: bool) {
        // A real check, not a `debug_assert!`. Every one of these three methods
        // turns `irq_num` into an **address**, and the kernel is compiled in
        // release, where a `debug_assert!` is not there at all. The numbers do
        // not all come from us either: see `handle_irq`.
        if !IRQ_RANGE.contains(&irq_num) {
            return;
        }
        set_bit(&mut self.enabled, irq_num, enable);
        self.apply_route(irq_num);
    }

    /// The harts `irq_num` should be enabled on now.
    fn route(&self, irq_num: usize) -> u64 {
        routing::targets(
            self.policy,
            irq_num,
            self.online,
            self.boot,
            bit_of(&self.everywhere, irq_num),
        )
    }

    /// Bring every online hart's enable bit for `irq_num` in line with
    /// whether it is on and where it is routed. Only bits that change are
    /// written.
    fn apply_route(&mut self, irq_num: usize) {
        let want = if bit_of(&self.enabled, irq_num) {
            self.route(irq_num)
        } else {
            0
        };
        let mask = 1 << (irq_num % 32);
        let mut newly_enabled = false;
        // Every online slot: the ones the route names, and every one that
        // could still hold the bit from before.
        let mut slots = self.online;
        while slots != 0 {
            let slot = slots.trailing_zeros() as usize;
            slots &= slots - 1;
            let mmio = self.enable_word(self.harts[slot] as usize, irq_num);
            let old = mmio.read();
            let new = if want & (1 << slot) != 0 {
                old | mask
            } else {
                old & !mask
            };
            if new != old {
                mmio.write(new);
                newly_enabled |= new & mask != 0;
            }
        }
        if newly_enabled {
            // Have the PLIC look again at what is pending. QEMU's (8.2,
            // `hw/intc/sifive_plic.c`) re-evaluates on a write to a
            // priority, a threshold or a claim register, but not on one to
            // an enable: a level source that went up while it was masked --
            // or while it was routed to another hart -- then stays pending,
            // enabled and undelivered until something else happens to touch
            // the PLIC. A driver that masks its line in the handler and
            // unmasks it when it next waits -- the userspace driver's
            // interrupt, `udriver=` -- hung on exactly that, the request
            // done and nobody told. Here, after *every* route change and not
            // only an unmask, so a source a joining hart or the console's
            // route moves onto a new hart is not left sitting either.
            // Writing the priority back as it is changes nothing on
            // hardware, which evaluates continuously.
            let priority = self.priority_base.add(irq_num);
            priority.write(priority.read());
            #[cfg(all(test, not(any(target_arch = "riscv32", target_arch = "riscv64"))))]
            test_hooks::REEVALUATED.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// The enable word holding `irq_num`'s bit in `hart`'s context.
    fn enable_word(&mut self, hart: usize, irq_num: usize) -> &mut Mmio<u32> {
        self.enable_base
            .add(PLIC_ENABLE_HART_OFFSET * hart + irq_num / 32)
    }

    /// Ask the PLIC what type of interrupt is occurred on the current hart.
    fn pending_irq(&mut self) -> Option<usize> {
        let hart_id = cpu_id() as usize;
        let irq_num = self
            .context_base
            .add(PLIC_CONTEXT_CLAIM_HART_OFFSET * hart_id + PLIC_CONTEXT_CLAIM)
            .read() as usize;
        // For whoever mutates this next: reading a claim of zero as a pending
        // source survives every test, and it is equivalent in effect rather than
        // a gap. Source 0 has no handler, no priority the range check will let
        // anything write, and a completion of zero is what the hardware ignores;
        // the only difference is `DRAIN_BURST` laps of an empty loop.
        if irq_num == 0 {
            None
        } else {
            Some(irq_num)
        }
    }

    /// Tell the PLIC we've served this IRQ.
    ///
    /// The completion goes to a fixed address -- the hart's own claim register --
    /// so any value is safe to write, and a source the PLIC claimed has to be
    /// completed whatever its number, or the PLIC never stops offering it.
    ///
    /// And it has to be completed with the source *enabled* in this hart's
    /// context: the PLIC spec has a completion for a source that is not
    /// enabled for the target silently ignored, which leaves its gateway
    /// waiting for a completion that never comes and the device never
    /// interrupts again. The handler runs with the lock released, so by now
    /// the source may well be off here: the handler masked its own line (the
    /// storm limiter does), another hart masked it, or a hart joining moved
    /// its `spread` route elsewhere. So the bit is turned on for the
    /// completion and put back right after, under the lock, so no route
    /// change can land in between. (QEMU 8.2 does not check, which is why
    /// this never showed there.)
    fn eoi(&mut self, irq_num: usize) {
        let hart_id = cpu_id() as usize;
        let in_range = IRQ_RANGE.contains(&irq_num);
        let mask = 1u32 << (irq_num % 32);
        let restore = if in_range {
            let word = self.enable_word(hart_id, irq_num);
            let old = word.read();
            if old & mask == 0 {
                word.write(old | mask);
                Some(old)
            } else {
                None
            }
        } else {
            None
        };
        #[cfg(all(test, not(any(target_arch = "riscv32", target_arch = "riscv64"))))]
        if in_range {
            let on = self.enable_word(hart_id, irq_num).read() & mask != 0;
            test_hooks::COMPLETED_ENABLED.store(on, Ordering::SeqCst);
        }
        self.context_base
            .add(PLIC_CONTEXT_CLAIM + PLIC_CONTEXT_CLAIM_HART_OFFSET * hart_id)
            .write(irq_num as _);
        if let Some(old) = restore {
            self.enable_word(hart_id, irq_num).write(old);
        }
    }

    /// Set the priority for the irq_num. See [`toggle`](Self::toggle) on the
    /// guard.
    fn set_priority(&mut self, irq_num: usize, priority: u8) {
        if !IRQ_RANGE.contains(&irq_num) {
            return;
        }
        self.priority_base.add(irq_num).write(priority as _);
    }

    /// Set this hart's priority threshold: a source interrupts it only if its
    /// own priority is strictly greater.
    ///
    /// The stride is the **context** one, which is what a threshold lives in. It
    /// used to be spelled `PLIC_PRIORITY_HART_OFFSET`, a stride of the priority
    /// array that does not exist; the two happened to be the same number, so it
    /// worked, and changing either one would have sent every hart's threshold but
    /// hart 0's to the wrong address with nothing to say so.
    fn set_threshold(&mut self, threshold: u8) {
        let hart_id = cpu_id() as usize;
        self.context_base
            .add(PLIC_CONTEXT_CLAIM_HART_OFFSET * hart_id + PLIC_CONTEXT_THRESHOLD)
            .write(threshold as _);
    }

    fn init_hart(&mut self) {
        self.set_threshold(1);
        let hart = cpu_id();
        let slot = match self.harts[..self.nharts].iter().position(|&h| h == hart) {
            Some(slot) => slot,
            None if self.nharts < self.harts.len() => {
                self.harts[self.nharts] = hart;
                self.nharts += 1;
                self.nharts - 1
            }
            // More harts than a routing set can name: this one takes no
            // shared interrupts, which is still a working machine.
            None => return,
        };
        let bit = 1u64 << slot;
        if self.boot == 0 {
            self.boot = bit;
        }
        self.online |= bit;
        // A hart joining moves `spread` routes, and is a target of `all` and
        // of the console: route every source that is on again.
        for irq in IRQ_RANGE {
            if bit_of(&self.enabled, irq) {
                self.apply_route(irq);
            }
        }
    }
}

impl Plic {
    pub fn new(base: usize) -> Self {
        let mut inner = PlicUnlocked {
            priority_base: unsafe { Mmio::<u32>::from_base(base + PLIC_PRIORITY_BASE) },
            enable_base: unsafe { Mmio::<u32>::from_base(base + PLIC_ENABLE_BASE) },
            context_base: unsafe { Mmio::<u32>::from_base(base + PLIC_CONTEXT_BASE) },
            manager: IrqManager::new(IRQ_RANGE),
            enabled: [0; 1024 / 32],
            everywhere: [0; 1024 / 32],
            harts: [0; 64],
            nharts: 0,
            online: 0,
            boot: 0,
            policy: routing::routing(),
        };
        inner.init_hart();
        Self {
            inner: Mutex::new(inner),
        }
    }
}

impl Scheme for Plic {
    fn name(&self) -> &str {
        "riscv-plic"
    }

    fn handle_irq(&self, _unused: usize) {
        // Bounded: a level-triggered source whose handler does not quiesce it
        // is claimed again the instant it is acknowledged. The rest of the
        // queue arrives on the next interrupt, which is still asserted.
        let cut_short = bounded_drain(DRAIN_BURST, || {
            // CRITICAL: claim and look the handler up under the lock, then
            // RELEASE it before running the handler. `self.inner` is the one
            // lock every hart needs to service its own interrupts *and* the one
            // `mask`, `unmask` and `register_handler` take, so a handler that
            // touches its own line -- which is what quiescing a device looks
            // like -- deadlocked the hart while holding it, and every other
            // hart's next interrupt deadlocked behind it. Holding it across the
            // handler also serialised all harts on one lock for the whole
            // duration of every handler, which is not what a PLIC's per-hart
            // contexts are for.
            //
            // The x86 path fixed exactly this and wrote down why
            // (`x86_apic::handle_irq`: "a self-deadlock that pinned the CPU
            // ... and froze every other core. This never reproduced under 2
            // emulated CPUs"); this driver and the GIC-400 were still doing it.
            // `net::msi_mask` names the caller: "the storm self-limiter calls
            // this from inside the ISR".
            // Cloning the handler out keeps the closure alive even if another
            // hart unregisters it while it runs.
            let (irq_num, handler) = {
                let mut inner = self.inner.lock();
                match inner.pending_irq() {
                    Some(irq_num) => (irq_num, inner.manager.get(irq_num)),
                    None => return false,
                }
            };
            trace!("riscv plic handle irq: {}", irq_num);
            crate::irq::observe::note(irq_num);
            // The vtable and heap-smash gates live in `run_irq_handler`, once,
            // for all three architectures.
            if let Err(DeviceError::InvalidParam) = run_irq_handler(irq_num, handler) {
                warn!("no registered handler for IRQ {}!", irq_num);
                // Silence it: priority 0 is "never interrupt". `irq_num` came
                // out of a device register, so `set_priority` checks it before
                // turning it into an address. Only for "nothing registered":
                // a handler that is registered and was refused for a suspect
                // vtable comes back as a different error, and dropping the
                // source's priority there would lose the device for good.
                self.inner.lock().set_priority(irq_num, 0);
            }
            self.inner.lock().eoi(irq_num);
            true
        });
        if cut_short {
            warn!(
                "[plic] {} interrupts in one pass; more pending",
                DRAIN_BURST
            );
        }
    }
}

impl IrqScheme for Plic {
    fn is_valid_irq(&self, irq_num: usize) -> bool {
        IRQ_RANGE.contains(&irq_num)
    }

    fn mask(&self, irq_num: usize) -> DeviceResult {
        if self.is_valid_irq(irq_num) {
            self.inner.lock().toggle(irq_num, false);
            Ok(())
        } else {
            Err(DeviceError::InvalidParam)
        }
    }

    fn unmask(&self, irq_num: usize) -> DeviceResult {
        if self.is_valid_irq(irq_num) {
            self.inner.lock().toggle(irq_num, true);
            Ok(())
        } else {
            Err(DeviceError::InvalidParam)
        }
    }

    fn register_handler(&self, irq_num: usize, handler: IrqHandler) -> DeviceResult {
        let mut inner = self.inner.lock();
        // The id the manager *assigned*, not the one that was asked for:
        // `register_handler(0, ..)` means "allocate one", and this used to raise
        // the priority of source 0 -- which is "no interrupt" and does not
        // exist, so the write was dropped by the range check -- while the
        // handler went in at the allocated id, whose priority stayed at 0.
        // Priority 0 is "never interrupt", so the device was registered,
        // enabled, and silent.
        let assigned = inner.manager.register_handler(irq_num, handler)?;
        // Above this hart's threshold, which `init_hart` sets to 1: a source
        // interrupts only if its priority is strictly greater.
        inner.set_priority(assigned, 7);
        Ok(())
    }

    fn unregister(&self, irq_num: usize) -> DeviceResult {
        let mut inner = self.inner.lock();
        inner.manager.unregister_handler(irq_num).map(|_| {
            // The mirror of `register_handler`, which raises the priority to 7.
            // Without this the source keeps its priority and, if it is still
            // enabled, keeps interrupting: every one of them then arrives at
            // `handle_irq` with no handler, which logs a line and silences it
            // there -- so the line was printed once per spurious interrupt on a
            // level-triggered source, from a driver having done nothing wrong.
            inner.set_priority(irq_num, 0);
        })
    }

    fn init_hart(&self) {
        self.inner.lock().init_hart();
    }

    fn route_to_every_cpu(&self, irq_num: usize) {
        if !self.is_valid_irq(irq_num) {
            return;
        }
        let mut inner = self.inner.lock();
        set_bit(&mut inner.everywhere, irq_num, true);
        inner.apply_route(irq_num);
    }
}

/// The hart this code is running on, which every per-hart register address in
/// this file is computed from.
#[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
fn cpu_id() -> u8 {
    let mut cpu_id;
    unsafe {
        core::arch::asm!("mv {0}, tp", out(reg) cpu_id);
    }
    cpu_id
}

/// The host copy of this driver (see `irq/mod.rs`) has no `tp` to read, so the
/// hart it is running on is whatever a test says it is.
///
/// This matters more here than it would for a GIC, whose per-core registers are
/// *banked* -- the same address, answering differently per core -- so a host
/// buffer stands in for one core and that is that. Every per-hart register of a
/// PLIC is a different **address**, computed from this number, so a test that
/// cannot choose the hart cannot see the arithmetic that picks the address.
#[cfg(not(any(target_arch = "riscv32", target_arch = "riscv64")))]
fn cpu_id() -> u8 {
    HOST_HART.load(Ordering::Relaxed)
}

#[cfg(not(any(target_arch = "riscv32", target_arch = "riscv64")))]
static HOST_HART: AtomicU8 = AtomicU8::new(0);

/// What the host tests cannot see in a memory fake: the moment of a
/// completion, and a write of a register with the value it already holds.
#[cfg(all(test, not(any(target_arch = "riscv32", target_arch = "riscv64"))))]
mod test_hooks {
    use core::sync::atomic::{AtomicBool, AtomicUsize};
    /// Whether the source's enable bit was set in the completing hart's
    /// context when the last completion was written.
    pub static COMPLETED_ENABLED: AtomicBool = AtomicBool::new(false);
    /// Pending re-evaluations forced after a route change.
    pub static REEVALUATED: AtomicUsize = AtomicUsize::new(0);
}

/// The PLIC had no tests, because it is `cfg`-ed to riscv and nothing that runs
/// tests builds it (see `irq/mod.rs`). What that hid is the two kinds of thing a
/// host buffer answers for *exactly*: an address computed from a hart number,
/// and a number the driver reads out of a device register and uses as one.
///
/// The claim register is the second. It is the PLIC telling the hart which
/// source to service, and the driver turned that number into an MMIO address
/// with a `debug_assert!` in front of it -- which the kernel, compiled in
/// release, does not have at all.
#[cfg(all(test, not(any(target_arch = "riscv32", target_arch = "riscv64"))))]
mod plic_tests {
    use super::*;
    use alloc::sync::Arc;
    use alloc::vec::Vec;
    use core::sync::atomic::AtomicUsize;

    /// A PLIC's register file in host memory: 4 MiB covers the priority array,
    /// every hart's enable bits and the contexts of 255 harts.
    struct Fake {
        words: &'static mut [u32],
        base: usize,
    }

    impl Fake {
        fn new() -> Self {
            // `vec!`, not `Box::new([0; N])`: the array form is built on the
            // stack first in a debug build, and 4 MiB there is a stack
            // overflow before `main`.
            let words: &'static mut [u32] = alloc::vec![0u32; 0x10_0000].leak();
            let base = words.as_ptr() as usize;
            Self { words, base }
        }

        fn plic(&self) -> Plic {
            Plic::new(self.base)
        }

        fn priority(&self, irq: usize) -> u32 {
            self.words[PLIC_PRIORITY_BASE / 4 + irq]
        }

        fn set_priority(&mut self, irq: usize, value: u32) {
            self.words[PLIC_PRIORITY_BASE / 4 + irq] = value;
        }

        fn enables(&self, hart: usize, irq: usize) -> u32 {
            self.words[PLIC_ENABLE_BASE / 4 + PLIC_ENABLE_HART_OFFSET * hart + irq / 32]
        }

        fn threshold(&self, hart: usize) -> u32 {
            self.words[Self::context(hart) + PLIC_CONTEXT_THRESHOLD]
        }

        fn claim(&self, hart: usize) -> u32 {
            self.words[Self::context(hart) + PLIC_CONTEXT_CLAIM]
        }

        /// Offer `irq` to `hart`, the way the PLIC does: its claim register
        /// reads as the source id until something completes it.
        ///
        /// The one thing host memory cannot model: on a real PLIC *reading* the
        /// claim register claims the source and clears its pending bit, while
        /// *writing* the same address completes it. Here both are plain memory,
        /// and `eoi` writes the id back after the handler returns, so an offered
        /// source stays offered -- exactly like a level-triggered line whose
        /// handler never quiesced the device. Every pass therefore runs to
        /// `DRAIN_BURST`, and a test that wants to look at one interrupt gates
        /// its handler on the first call.
        fn offer(&mut self, hart: usize, irq: u32) {
            let at = Self::context(hart) + PLIC_CONTEXT_CLAIM;
            self.words[at] = irq;
        }

        /// A raw word of the register file, for checking that a write the
        /// driver should not have made was not made.
        fn word(&self, index: usize) -> u32 {
            self.words[index]
        }

        fn poke(&mut self, index: usize, value: u32) {
            self.words[index] = value;
        }

        fn context(hart: usize) -> usize {
            PLIC_CONTEXT_BASE / 4 + PLIC_CONTEXT_CLAIM_HART_OFFSET * hart
        }
    }

    /// `cpu_id()` reads one process-wide static on the host, so the tests that
    /// care which hart they are on take turns. (The CI runs this suite with
    /// `--test-threads=1` anyway; this makes it true without the flag.)
    static HART: crate::sync::Mutex<()> = crate::sync::Mutex::new(());

    struct OnHart(#[allow(dead_code)] crate::sync::MutexGuard<'static, ()>);

    impl OnHart {
        fn new(hart: u8) -> Self {
            let guard = HART.lock();
            HOST_HART.store(hart, Ordering::Relaxed);
            Self(guard)
        }

        /// Move to another hart, the way the same driver is entered from a
        /// different core.
        fn now(&self, hart: u8) {
            HOST_HART.store(hart, Ordering::Relaxed);
        }
    }

    impl Drop for OnHart {
        fn drop(&mut self) {
            HOST_HART.store(0, Ordering::Relaxed);
        }
    }

    /// A handler that counts its calls.
    fn counting() -> (IrqHandler, Arc<AtomicUsize>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = hits.clone();
        (
            Arc::new(move || {
                seen.fetch_add(1, Ordering::SeqCst);
            }),
            hits,
        )
    }

    #[test]
    fn a_handler_runs_with_the_plics_lock_released() {
        // THE one. `self.inner` is the single lock a hart needs to claim an
        // interrupt *and* the one `mask`, `unmask` and `register_handler` take,
        // and the handler used to run inside it. Quiescing a device is exactly
        // what masking your own line looks like, so the first driver to do it
        // deadlocked its own hart while holding the lock every other hart
        // needs -- and `net::msi_mask` says in so many words that this happens:
        // "the storm self-limiter calls this from inside the ISR".
        //
        // `try_lock`, not `lock`, so a regression fails this test in
        // microseconds instead of hanging the run.
        let _hart = OnHart::new(0);
        let mut fake = Fake::new();
        let plic = Arc::new(fake.plic());
        let calls = Arc::new(AtomicUsize::new(0));
        let nth = calls.clone();
        let back = Arc::downgrade(&plic);
        plic.register_handler(
            7,
            Arc::new(move || {
                // First call only: the line stays asserted in a memory fake
                // (see `offer`), so this handler is entered `DRAIN_BURST` times.
                if nth.fetch_add(1, Ordering::SeqCst) > 0 {
                    return;
                }
                let plic = back.upgrade().unwrap();
                // Asked *before* the call below, and asserted on the spot: the
                // mask is what would spin here forever, so this is the line
                // that has to fail, not hang.
                assert!(
                    plic.inner.try_lock().is_some(),
                    "the handler is running with the PLIC locked"
                );
                // And the real thing the lock was blocking: a handler that
                // quiesces its own line.
                plic.mask(7).unwrap();
            }),
        )
        .unwrap();

        fake.offer(0, 7);
        plic.handle_irq(0);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            DRAIN_BURST,
            "the handler was never entered"
        );
        assert_eq!(
            fake.enables(0, 7) & (1 << 7),
            0,
            "the handler's own mask did not reach the enable bits"
        );
    }

    #[test]
    fn a_number_the_claim_register_invents_is_never_turned_into_an_address() {
        // The claim register is a device register: firmware, a misprogrammed
        // PLIC or an unmapped window can put anything in it, and the driver
        // used it as a word index into the priority array behind a
        // `debug_assert!` -- which the kernel, built in release, does not
        // have. The two below are picked to land inside this fake's 4 MiB so
        // the test can see the write; the real one segfaults a host and
        // corrupts a board.
        let _hart = OnHart::new(0);
        let mut fake = Fake::new();
        for invented in [IRQ_RANGE.end, 0x8_0000, 0xF_FFFF] {
            let plic = fake.plic();
            fake.poke(invented, 0xA5A5_A5A5);
            fake.offer(0, invented as u32);
            plic.handle_irq(0);
            assert_eq!(
                fake.word(invented),
                0xA5A5_A5A5,
                "source {} was turned into an address",
                invented
            );
        }
    }

    #[test]
    fn a_source_with_no_handler_is_silenced_instead_of_interrupting_forever() {
        // A level-triggered source nobody claimed is asserted again the instant
        // it is completed. Priority 0 is "never interrupt", and it is the only
        // thing that stops the hart taking that interrupt for the rest of the
        // boot.
        let _hart = OnHart::new(0);
        let mut fake = Fake::new();
        let plic = fake.plic();
        fake.set_priority(5, 7);
        fake.offer(0, 5);
        plic.handle_irq(0);
        assert_eq!(fake.priority(5), 0, "the source was left interrupting");
    }

    #[test]
    fn a_handler_refused_because_the_heap_is_suspect_does_not_lose_its_source() {
        // "Nothing registered" and "registered but refused" are different
        // answers and only the first earns priority 0. Dropping the priority of
        // a live device because this hart has seen corruption somewhere else
        // would lose that device for the rest of the boot, on top of the
        // interrupt that was already skipped.
        let _hart = OnHart::new(0);
        let _gate = crate::utils::fat_ptr::GateForTest::new();
        let mut fake = Fake::new();
        let plic = fake.plic();
        let (handler, hits) = counting();
        plic.register_handler(9, handler).unwrap();
        assert_eq!(fake.priority(9), 7);

        crate::utils::fat_ptr::note_heap_smash_suspected();
        fake.offer(0, 9);
        plic.handle_irq(0);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "the handler was called through after a smash"
        );
        assert_eq!(fake.priority(9), 7, "a refused handler lost its source");
    }

    #[test]
    fn registering_a_handler_raises_the_source_above_this_harts_threshold() {
        // A source interrupts only if its priority is strictly greater than the
        // hart's threshold, which `init_hart` sets to 1. A registered handler
        // that leaves the priority at 0 is a device that is enabled, has an
        // ISR, and never fires.
        let _hart = OnHart::new(0);
        let fake = Fake::new();
        let plic = fake.plic();
        plic.register_handler(9, Arc::new(|| {})).unwrap();
        assert!(
            fake.priority(9) > fake.threshold(0),
            "priority {} does not clear threshold {}",
            fake.priority(9),
            fake.threshold(0)
        );
    }

    #[test]
    fn asking_for_any_free_source_raises_the_priority_of_the_one_that_was_given() {
        // `register_handler(0, ..)` means "allocate one". The priority went to
        // source 0 -- which is "nothing pending", not a source, so the range
        // check dropped the write -- while the handler went in at the allocated
        // id with its priority still 0. Enabled, handled, and silent.
        let _hart = OnHart::new(0);
        let fake = Fake::new();
        let plic = fake.plic();
        plic.register_handler(0, Arc::new(|| {})).unwrap();
        let raised: Vec<usize> = IRQ_RANGE.filter(|&irq| fake.priority(irq) > 0).collect();
        assert_eq!(
            raised.len(),
            1,
            "exactly one source should have been raised, not {:?}",
            raised
        );
    }

    #[test]
    fn unregistering_drops_the_sources_priority_back_to_zero() {
        // The mirror of registering. Without it the source keeps priority 7 and,
        // if it is still enabled, keeps interrupting: every one of those arrives
        // with no handler and is logged, once per interrupt on a level-triggered
        // line, from a driver having done nothing wrong.
        let _hart = OnHart::new(0);
        let fake = Fake::new();
        let plic = fake.plic();
        plic.register_handler(9, Arc::new(|| {})).unwrap();
        assert_eq!(fake.priority(9), 7);
        plic.unregister(9).unwrap();
        assert_eq!(fake.priority(9), 0, "the source was left at priority 7");
    }

    #[test]
    fn each_hart_claims_and_completes_through_its_own_context() {
        // Every per-hart register of a PLIC is a different address, computed
        // from `cpu_id()`. Drop the hart from any one of those sums and hart 0's
        // registers answer for the whole machine.
        let _hart = OnHart::new(0);
        let mut fake = Fake::new();
        let plic = fake.plic();
        let (handler, hits) = counting();
        plic.register_handler(11, handler).unwrap();

        // Offered to hart 3 only. Hart 0 sees nothing.
        fake.offer(3, 11);
        plic.handle_irq(0);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "hart 0 serviced an interrupt offered to hart 3"
        );

        _hart.now(3);
        plic.handle_irq(0);
        assert_eq!(hits.load(Ordering::SeqCst), DRAIN_BURST);
        // The completion went to hart 3's claim register, which is where the
        // source was offered; no other hart's context was touched. Both
        // neighbours, because an address computed from the hart is as easy to
        // get wrong by one as to forget entirely.
        assert_eq!(fake.claim(3), 11);
        assert_eq!(fake.claim(2), 0, "the completion went to hart 2");
        assert_eq!(fake.claim(4), 0, "the completion went to hart 4");
        assert_eq!(fake.claim(0), 0, "the completion went to hart 0");
    }

    #[test]
    fn enabling_a_source_sets_one_bit_in_this_harts_own_enable_word() {
        let _hart = OnHart::new(2);
        let fake = Fake::new();
        let plic = fake.plic();
        plic.unmask(40).unwrap();
        assert_eq!(
            fake.enables(2, 40),
            1 << 8,
            "40 is bit 8 of the second word"
        );
        assert_eq!(fake.enables(0, 40), 0, "hart 0's bank was touched");
        plic.mask(40).unwrap();
        assert_eq!(fake.enables(2, 40), 0);
    }

    #[test]
    fn this_harts_threshold_goes_in_this_harts_context() {
        // `set_threshold` used the stride of the *priority* array. The two
        // happen to be the same number, so it worked; changing either would
        // have sent every hart's threshold but hart 0's to the wrong address
        // with nothing to say so. What a test can still catch is the hart
        // dropping out of the sum altogether.
        let _hart = OnHart::new(5);
        let fake = Fake::new();
        let _plic = fake.plic();
        assert_eq!(fake.threshold(5), 1, "hart 5's threshold was not set");
        assert_eq!(fake.threshold(0), 0, "hart 0's threshold was set instead");
    }

    #[test]
    fn a_source_that_never_quiesces_does_not_spin_the_hart_forever() {
        // A level-triggered line whose handler does not shut the device up is
        // offered again the instant it is completed. The pass is bounded and the
        // rest arrives on the next interrupt, which is still asserted.
        let _hart = OnHart::new(0);
        let mut fake = Fake::new();
        let plic = fake.plic();
        let (handler, hits) = counting();
        plic.register_handler(13, handler).unwrap();
        fake.offer(0, 13);
        plic.handle_irq(0);
        assert_eq!(hits.load(Ordering::SeqCst), DRAIN_BURST);
        // And it came back.
    }

    #[test]
    fn a_claim_of_zero_ends_the_pass_without_running_anything() {
        let _hart = OnHart::new(0);
        let fake = Fake::new();
        let plic = fake.plic();
        let (handler, hits) = counting();
        plic.register_handler(1, handler).unwrap();
        // Nothing offered: the claim register reads 0.
        plic.handle_irq(0);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_source_outside_the_controllers_range_is_refused_by_name() {
        let _hart = OnHart::new(0);
        let fake = Fake::new();
        let plic = fake.plic();
        // 0 is "nothing pending" and 1024 is past the top of the id space.
        assert!(!plic.is_valid_irq(0));
        assert!(!plic.is_valid_irq(IRQ_RANGE.end));
        assert!(plic.mask(IRQ_RANGE.end).is_err());
        assert!(plic.unmask(IRQ_RANGE.end).is_err());
        assert!(plic.is_valid_irq(IRQ_RANGE.end - 1));
        assert!(plic.unmask(IRQ_RANGE.end - 1).is_ok());
    }

    /// A PLIC built on hart 0 under `policy`, with harts 1..`harts` brought
    /// up after it.
    fn routed(fake: &Fake, hart: &OnHart, policy: IrqRouting, harts: u8) -> Plic {
        hart.now(0);
        let plic = fake.plic();
        plic.inner.lock().policy = policy;
        for h in 1..harts {
            hart.now(h);
            plic.init_hart();
        }
        hart.now(0);
        plic
    }

    fn enabled_on(fake: &Fake, irq: usize, harts: u8) -> Vec<u8> {
        (0..harts)
            .filter(|&h| fake.enables(h as usize, irq) & (1 << (irq % 32)) != 0)
            .collect()
    }

    #[test]
    fn a_source_goes_where_the_policy_says_not_where_it_was_unmasked_from() {
        // The old bug: the enable bit set was the calling hart's, so a source
        // unmasked from hart 2 went to hart 2 whatever anything else said.
        let hart = OnHart::new(0);
        let fake = Fake::new();
        let plic = routed(&fake, &hart, IrqRouting::Boot, 4);
        hart.now(2);
        plic.unmask(41).unwrap();
        assert_eq!(enabled_on(&fake, 41, 4), [0]);
    }

    #[test]
    fn a_mask_from_any_hart_turns_the_source_off_everywhere() {
        // And its other half: a mask only cleared the masking hart's bit, so
        // a source enabled on hart 1 and masked from hart 3 stayed on, and
        // kept interrupting a handler that had asked for silence.
        let hart = OnHart::new(0);
        let fake = Fake::new();
        let plic = routed(&fake, &hart, IrqRouting::All, 4);
        plic.unmask(41).unwrap();
        assert_eq!(enabled_on(&fake, 41, 4), [0, 1, 2, 3]);
        hart.now(3);
        plic.mask(41).unwrap();
        assert_eq!(enabled_on(&fake, 41, 4), [] as [u8; 0]);
    }

    #[test]
    fn spread_gives_each_source_one_hart_round_robin() {
        let hart = OnHart::new(0);
        let fake = Fake::new();
        let plic = routed(&fake, &hart, IrqRouting::Spread, 4);
        for irq in 40..48 {
            plic.unmask(irq).unwrap();
            assert_eq!(enabled_on(&fake, irq, 4), [(irq % 4) as u8], "source {irq}");
        }
    }

    #[test]
    fn a_hart_coming_up_later_takes_its_share_of_what_is_already_on() {
        // Everything the boot hart enabled during bring-up was enabled with
        // only the boot hart up. A hart that joins afterwards must move the
        // routes, or `spread` is `boot` with extra steps.
        let hart = OnHart::new(0);
        let fake = Fake::new();
        let plic = routed(&fake, &hart, IrqRouting::Spread, 1);
        plic.unmask(41).unwrap();
        assert_eq!(enabled_on(&fake, 41, 2), [0]);
        hart.now(1);
        plic.init_hart();
        assert_eq!(
            enabled_on(&fake, 41, 2),
            [1],
            "41 % 2 is hart 1, and only it"
        );
        assert_eq!(
            fake.enables(1, 40) & (1 << 8),
            0,
            "a source that is off stays off"
        );
    }

    #[test]
    fn the_console_reaches_every_hart_under_spread() {
        let hart = OnHart::new(0);
        let fake = Fake::new();
        let plic = routed(&fake, &hart, IrqRouting::Spread, 4);
        plic.route_to_every_cpu(10);
        plic.unmask(10).unwrap();
        assert_eq!(enabled_on(&fake, 10, 4), [0, 1, 2, 3]);
    }

    #[test]
    fn a_source_masked_while_its_handler_ran_is_still_completed_with_it_enabled() {
        // The PLIC ignores a completion for a source not enabled in the
        // completing context, and the gateway then never forwards that source
        // again. The handler runs with the lock released and may mask its
        // own line; the completion must still count.
        let hart = OnHart::new(0);
        let mut fake = Fake::new();
        let plic = Arc::new(routed(&fake, &hart, IrqRouting::Spread, 1));
        let back = Arc::downgrade(&plic);
        plic.register_handler(
            44,
            Arc::new(move || {
                back.upgrade().unwrap().mask(44).unwrap();
            }),
        )
        .unwrap();
        plic.unmask(44).unwrap();
        fake.offer(0, 44);
        test_hooks::COMPLETED_ENABLED.store(false, Ordering::SeqCst);
        plic.handle_irq(0);
        assert!(
            test_hooks::COMPLETED_ENABLED.load(Ordering::SeqCst),
            "completed in a context where the source was disabled"
        );
        assert_eq!(fake.claim(0), 44, "and completed");
        assert_eq!(
            enabled_on(&fake, 44, 1),
            [] as [u8; 0],
            "and the mask the handler asked for is back in place"
        );
    }

    #[test]
    fn a_source_routed_away_is_completed_on_the_hart_that_claimed_it() {
        // The other way to lose the bit: a hart joins while the handler runs
        // and `spread` moves the source to it.
        let hart = OnHart::new(0);
        let mut fake = Fake::new();
        let plic = Arc::new(routed(&fake, &hart, IrqRouting::Spread, 1));
        let back = Arc::downgrade(&plic);
        let h = Arc::new(AtomicUsize::new(0));
        let seen = h.clone();
        plic.register_handler(
            41,
            Arc::new(move || {
                if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                    // Hart 1 comes up (its init runs on hart 1).
                    HOST_HART.store(1, Ordering::Relaxed);
                    back.upgrade().unwrap().init_hart();
                    HOST_HART.store(0, Ordering::Relaxed);
                }
            }),
        )
        .unwrap();
        plic.unmask(41).unwrap();
        fake.offer(0, 41);
        test_hooks::COMPLETED_ENABLED.store(false, Ordering::SeqCst);
        plic.handle_irq(0);
        assert!(test_hooks::COMPLETED_ENABLED.load(Ordering::SeqCst));
        assert_eq!(
            enabled_on(&fake, 41, 2),
            [1],
            "41 % 2: the route stays moved"
        );
    }

    #[test]
    fn a_sparse_hart_id_past_63_still_gets_the_interrupts() {
        // Routing sets are dense slots, not raw hart ids: a boot hart
        // numbered 100 used to be left out of every set, and everything fell
        // back to hart 0's context, which no hart was reading.
        let hart = OnHart::new(100);
        let fake = Fake::new();
        let plic = fake.plic();
        plic.inner.lock().policy = IrqRouting::Boot;
        plic.unmask(41).unwrap();
        assert_eq!(
            fake.enables(100, 41) & (1 << 9),
            1 << 9,
            "hart 100's context"
        );
        assert_eq!(fake.enables(0, 41), 0, "not hart 0's");
        // And a second, also sparse, hart under spread.
        plic.inner.lock().policy = IrqRouting::Spread;
        hart.now(130);
        plic.init_hart();
        hart.now(100);
        plic.unmask(40).unwrap();
        plic.unmask(41).unwrap();
        assert_eq!(
            fake.enables(100, 40) & (1 << 8),
            1 << 8,
            "slot 0 is hart 100"
        );
        assert_eq!(
            fake.enables(130, 41) & (1 << 9),
            1 << 9,
            "slot 1 is hart 130"
        );
        assert_eq!(fake.enables(100, 41) & (1 << 9), 0);
    }

    #[test]
    fn moving_a_source_to_a_new_hart_has_the_plic_look_again() {
        // QEMU does not re-evaluate pending sources on an enable write, so a
        // pending source moved onto a joining hart sat undelivered.
        let hart = OnHart::new(0);
        let fake = Fake::new();
        let plic = routed(&fake, &hart, IrqRouting::Spread, 1);
        plic.unmask(41).unwrap();
        let before = test_hooks::REEVALUATED.load(Ordering::SeqCst);
        hart.now(1);
        plic.init_hart();
        assert!(
            test_hooks::REEVALUATED.load(Ordering::SeqCst) > before,
            "the route moved and nothing told the PLIC"
        );
        hart.now(0);
        let before = test_hooks::REEVALUATED.load(Ordering::SeqCst);
        plic.route_to_every_cpu(41);
        assert!(test_hooks::REEVALUATED.load(Ordering::SeqCst) > before);
    }
}
