mod consts;
mod ioapic;
mod lapic;

use self::consts::{X86_INT_BASE, X86_INT_LOCAL_APIC_BASE};
use self::ioapic::{IoApic, IoApicList};
use self::lapic::LocalApic;
use crate::prelude::{IrqHandler, IrqPolarity, IrqTriggerMode};
use crate::scheme::{IrqScheme, Scheme};
use crate::sync::Mutex;
use crate::utils::{run_irq_handler, run_irq_handler_ref, IrqManager};
use crate::{DeviceError, DeviceResult, PhysAddr, VirtAddr};
use core::ops::Range;
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};

const IOAPIC_IRQ_RANGE: Range<usize> = X86_INT_BASE..X86_INT_LOCAL_APIC_BASE;
/// Where the vectors the PCI bus reserves for the MSIs it arms start: above
/// the 24 lines of the first I/O APIC, whose GSIs take the vectors from
/// `X86_INT_BASE` up (`IoApic::init`) when they are registered, which may be
/// after the bus has armed its devices. The same 56 the bus's old counter
/// started at (irq 24, vector irq + 32).
const MSI_RESERVE_RANGE: Range<usize> = X86_INT_BASE + 24..X86_INT_LOCAL_APIC_BASE;
const LAPIC_IRQ_RANGE: Range<usize> = 0..16;

type Phys2VirtFn = fn(paddr: PhysAddr) -> VirtAddr;

/// Advanced Programmable Interrupt Controller
pub struct Apic {
    ioapic_list: IoApicList,
    manager_ioapic: Mutex<IrqManager<256>>,
    manager_lapic: Mutex<IrqManager<16>>,
    /// The lines `configure` was told are level triggered, by number.
    level_lines: Bits,
    /// The vectors [`IrqScheme::msi_reserve_vector`] handed out: taken in
    /// `manager_ioapic` whether a handler is on them or not. Read and
    /// written with `manager_ioapic` held.
    reserved: Bits,
    /// The vectors whose end of interrupt is written after the handler; see
    /// [`Bits`].
    late_eoi: Bits,
    /// The local APIC handlers (timer, IPI, ...) as [`Apic::handle_irq`]
    /// reads them: with no lock and no `Arc` clone. See [`LapicSlots`].
    lapic_fast: LapicSlots,
}

/// A lock-free copy of `manager_lapic`'s table, for the dispatch side.
///
/// The timer and the IPI vector fire on every CPU, the timer 250 times a
/// second, and each one took the one global `manager_lapic` lock and bumped
/// and dropped the handler's shared `Arc` count: every CPU's every tick
/// bounced the same two cache lines. A slot is published once, with the
/// manager lock held, when [`Apic::register_local_apic_handler`] succeeds,
/// and **never freed**: a local APIC handler is registered at boot and never
/// unregistered (there is no path that removes one), so the reader can borrow
/// it for as long as the call lasts. A replaced pointer, should one ever be,
/// is leaked rather than freed under a CPU that may be running it.
struct LapicSlots([AtomicPtr<IrqHandler>; LAPIC_IRQ_RANGE.end]);

impl Default for LapicSlots {
    fn default() -> Self {
        Self(core::array::from_fn(|_| {
            AtomicPtr::new(core::ptr::null_mut())
        }))
    }
}

impl LapicSlots {
    fn publish(&self, slot: usize, handler: IrqHandler) {
        if let Some(cell) = self.0.get(slot) {
            let new = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(handler));
            // The old one, if any, is leaked on purpose: see above.
            cell.store(new, Ordering::Release);
        }
    }

    fn get(&self, slot: usize) -> Option<&IrqHandler> {
        let ptr = self.0.get(slot)?.load(Ordering::Acquire);
        // SAFETY: a published pointer came from `Box::into_raw` and is never
        // freed.
        unsafe { ptr.as_ref() }
    }
}

/// One bit for each of 256 lines or vectors, read on every interrupt with no
/// lock.
///
/// It exists for the level triggered lines of an I/O APIC (a classic PCI
/// line). Such a line is announced again the moment the end of interrupt is
/// written while the card still holds it down, and the card holds it until
/// its handler has answered. Written before the handler, as an edge or an MSI
/// wants, every interrupt of such a card arrived twice, the second with
/// nothing to say: about two wasted interrupts for each echo of a small
/// packet. For these vectors the end of interrupt goes after the handler.
#[derive(Default)]
struct Bits([AtomicU64; 4]);

impl Bits {
    fn set(&self, n: usize, on: bool) {
        let Some(word) = self.0.get(n / 64) else {
            return;
        };
        let bit = 1u64 << (n % 64);
        if on {
            word.fetch_or(bit, Ordering::Relaxed);
        } else {
            word.fetch_and(!bit, Ordering::Relaxed);
        }
    }

    fn get(&self, n: usize) -> bool {
        self.0
            .get(n / 64)
            .is_some_and(|w| w.load(Ordering::Relaxed) & (1u64 << (n % 64)) != 0)
    }
}

impl Apic {
    /// APIC id of the boot processor, as an MSI/IOAPIC physical destination
    /// (8 bits: the legacy, non-remapped format can address no more).
    pub fn bsp_apic_id() -> u8 {
        lapic::LocalApic::bsp_id()
    }

    /// Construct a new `Apic`.
    pub fn new(acpi_rsdp: usize, phys_to_virt: Phys2VirtFn) -> Self {
        Self {
            ioapic_list: IoApicList::new(acpi_rsdp, phys_to_virt),
            manager_ioapic: Mutex::new(IrqManager::new(IOAPIC_IRQ_RANGE)),
            manager_lapic: Mutex::new(IrqManager::new(LAPIC_IRQ_RANGE)),
            level_lines: Bits::default(),
            late_eoi: Bits::default(),
            reserved: Bits::default(),
            lapic_fast: LapicSlots::default(),
        }
    }

    fn with_ioapic<F>(&self, gsi: u32, op: F) -> DeviceResult
    where
        F: FnOnce(&IoApic) -> DeviceResult,
    {
        if let Some(apic) = self.ioapic_list.find(gsi) {
            op(apic)
        } else {
            error!(
                "cannot find IOAPIC for global system interrupt number {}",
                gsi
            );
            Err(DeviceError::InvalidParam)
        }
    }

    pub fn send_init_ipi(dest: u32) {
        if LocalApic::is_initialized() {
            Self::local_apic().send_init_ipi(dest);
        }
    }

    pub fn send_sipi(vector: u8, dest: u32) {
        if LocalApic::is_initialized() {
            Self::local_apic().send_sipi(vector, dest);
        }
    }

    pub fn send_ipi_to(vector: u8, dest: u32) {
        if LocalApic::is_initialized() {
            Self::local_apic().send_ipi_to(vector, dest);
        }
    }

    /// An NMI to the one Local APIC `dest` (a hardware APIC id).
    pub fn send_nmi_to(dest: u32) {
        if LocalApic::is_initialized() {
            Self::local_apic().send_nmi_to(dest);
        }
    }

    /// [diag] Broadcast an NMI to every other CPU (reaches cores spinning with
    /// interrupts disabled).
    pub fn send_nmi_all_others() {
        if LocalApic::is_initialized() {
            Self::local_apic().send_nmi_all_others();
        }
    }

    pub fn init_local_apic_bsp(phys_to_virt: Phys2VirtFn) {
        unsafe { LocalApic::init_bsp(phys_to_virt) }
    }

    pub fn init_local_apic_ap() {
        if LocalApic::is_initialized() {
            unsafe { LocalApic::init_ap() }
        }
    }

    /// [diag/repair] The highest vector the calling CPU has in service.
    pub fn highest_in_service() -> Option<u8> {
        lapic::highest_in_service()
    }

    /// [diag] The calling CPU's ISR words, lowest first.
    pub fn isr_words() -> [u32; 8] {
        lapic::isr_words()
    }

    /// [repair] End of interrupt for the calling CPU's highest in-service
    /// vector.
    pub fn eoi_raw() {
        LocalApic::eoi_raw()
    }

    pub fn local_apic_ready() -> bool {
        LocalApic::is_initialized()
    }

    pub fn local_apic<'a>() -> &'a mut LocalApic {
        unsafe { LocalApic::get() }
    }

    /// COSTURA DE TEST. Is there a local APIC to write the end of interrupt
    /// to, and the write itself.
    ///
    /// `handle_irq` decides three things about the end of interrupt -- a level
    /// line gets it after its handler, everything else before, and the
    /// spurious vector never gets one -- and NONE of them could be measured,
    /// because in the test build there is no local APIC:
    /// `LocalApic::is_initialized()` is `APIC_BASE != 0` and nothing sets
    /// `APIC_BASE`, so every one of those branches was dead code and six
    /// mutations of them survived the whole suite. `APIC_BASE` cannot simply
    /// be set either: `eoi()` writes to MMIO, so a made-up base writes over
    /// whatever is at that address.
    ///
    /// So the two steps go through here. Outside `cfg(test)` this is exactly
    /// the code it replaces, inlined, and the kernel builds the same
    /// instructions; under `cfg(test)` the presence is a flag a test sets and
    /// the write is a count a test reads.
    #[cfg(not(test))]
    fn apic_present() -> bool {
        LocalApic::is_initialized()
    }

    #[cfg(not(test))]
    fn ack_interrupt() {
        Self::local_apic().eoi();
    }

    #[cfg(test)]
    fn apic_present() -> bool {
        tests::TEST_APIC_PRESENT.with(|f| f.get())
    }

    #[cfg(test)]
    fn ack_interrupt() {
        tests::TEST_EOIS.with(|n| n.set(n.get() + 1));
    }

    pub fn register_local_apic_handler(&self, vector: usize, handler: IrqHandler) -> DeviceResult {
        // The spurious vector is the base itself, so its slot number is zero --
        // and zero is how `IrqManager::register_handler` is told to *allocate*
        // a slot instead of taking the one it was given. It would answer `Ok`
        // having put the handler somewhere else entirely, and `handle_irq`
        // returns before dispatching this vector in any case, because Intel
        // requires the spurious interrupt not to be acknowledged.
        if vector == consts::X86_INT_APIC_SPURIOUS {
            error!("the spurious interrupt vector takes no handler");
            return Err(DeviceError::InvalidParam);
        }
        if vector >= X86_INT_LOCAL_APIC_BASE {
            let slot = vector - X86_INT_LOCAL_APIC_BASE;
            let mut manager = self.manager_lapic.lock();
            let slot = manager.register_handler(slot, handler.clone())?;
            self.lapic_fast.publish(slot, handler);
            Ok(())
        } else {
            error!("invalid local APIC interrupt vector {}", vector);
            Err(DeviceError::InvalidParam)
        }
    }

    /// Is `gsi` a vector delivered straight to the local APIC by the device --
    /// an MSI -- rather than a line an I/O APIC routes?
    ///
    /// The two live in one numbering space and one handler table, so telling
    /// them apart is a matter of asking whether any I/O APIC claims the number.
    fn is_msi_vector(&self, gsi: usize) -> bool {
        self.ioapic_list.find(gsi as _).is_none() && IOAPIC_IRQ_RANGE.contains(&gsi)
    }
}

impl Scheme for Apic {
    fn name(&self) -> &str {
        "x86-apic"
    }

    fn handle_irq(&self, vector: usize) {
        // Intel: the spurious-interrupt vector must NOT write EOI.
        // A level triggered line gets its end of interrupt after the handler
        // (see `Bits`); everything else gets it here.
        let late = self.late_eoi.get(vector);
        if !late && vector != self::consts::X86_INT_APIC_SPURIOUS && Self::apic_present() {
            Self::ack_interrupt();
        }
        // CRITICAL: look the handler up under the manager lock, then RELEASE the
        // lock before invoking it. `manager_lapic`/`manager_ioapic` are single
        // global Mutexes taken on every interrupt (the LAPIC timer fires on
        // every CPU at 250 Hz), and the handlers re-enter this very path:
        // `timer_tick` runs a timer callback that can touch the IRQ subsystem,
        // and the old code (call under the lock) then re-acquired this same
        // global lock on the SAME CPU — a self-deadlock that pinned the CPU (and
        // the timer heap lock) forever and froze every other core. This never
        // reproduced under 2 emulated CPUs; it only bites on real multi-core
        // hardware. Cloning the `Arc` out keeps the closure alive even if
        // another CPU unregisters it while it runs.
        if vector == self::consts::X86_INT_APIC_SPURIOUS {
            return;
        }
        // The timer and the IPI: no lock, no `Arc` traffic (see `LapicSlots`).
        if vector >= X86_INT_LOCAL_APIC_BASE {
            if let Some(f) = self.lapic_fast.get(vector - X86_INT_LOCAL_APIC_BASE) {
                let _ = run_irq_handler_ref(vector, f);
                if late && Self::apic_present() {
                    Self::ack_interrupt();
                }
                return;
            }
        }
        let handler = if vector >= X86_INT_LOCAL_APIC_BASE {
            self.manager_lapic
                .lock()
                .get(vector - X86_INT_LOCAL_APIC_BASE)
        } else {
            self.manager_ioapic.lock().get(vector)
        };
        // The two gates this file worked out -- a sticky heap smash (device
        // IRQs from PS/2, the UART and xHCI were still calling through after a
        // null-[rsp] soft-smash with in_timer_callback=false) and a null or
        // non-kernel vtable -- now live in `run_irq_handler`, which every
        // architecture's dispatcher calls once it has let its table lock go.
        // The PLIC had only the second and the GIC-400 had neither.
        if let Err(DeviceError::InvalidParam) = run_irq_handler(vector, handler) {
            // Rate-limited: an MSI vector whose driver died keeps firing as
            // fast as the device raises it (a busy NIC), and an unthrottled
            // line per interrupt floods the serial console. The first few per
            // vector, then only at power-of-two counts.
            static UNHANDLED: [AtomicU32; 256] = [const { AtomicU32::new(0) }; 256];
            let n = UNHANDLED[vector & 0xff].fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 4 || n.is_power_of_two() {
                warn!(
                    "no registered handler for interrupt vector {}! ({} so far)",
                    vector, n
                );
            }
        }
        if late && Self::apic_present() {
            Self::ack_interrupt();
        }
    }
}

impl IrqScheme for Apic {
    fn is_valid_irq(&self, gsi: usize) -> bool {
        self.ioapic_list.find(gsi as _).is_some()
            || (X86_INT_BASE..X86_INT_LOCAL_APIC_BASE).contains(&gsi)
    }

    fn mask(&self, gsi: usize) -> DeviceResult {
        if let Some(apic) = self.ioapic_list.find(gsi as _) {
            apic.toggle(gsi as _, false);
            Ok(())
        } else if (X86_INT_BASE..X86_INT_LOCAL_APIC_BASE).contains(&gsi) {
            // MSI vector: effectively always unmasked at the APIC level,
            // managed at the PCI device level.
            Ok(())
        } else {
            error!(
                "cannot find IOAPIC for global system interrupt number {}",
                gsi
            );
            Err(DeviceError::InvalidParam)
        }
    }

    fn unmask(&self, gsi: usize) -> DeviceResult {
        if let Some(apic) = self.ioapic_list.find(gsi as _) {
            apic.toggle(gsi as _, true);
            Ok(())
        } else if (X86_INT_BASE..X86_INT_LOCAL_APIC_BASE).contains(&gsi) {
            // MSI vector
            Ok(())
        } else {
            error!(
                "cannot find IOAPIC for global system interrupt number {}",
                gsi
            );
            Err(DeviceError::InvalidParam)
        }
    }

    fn configure(&self, gsi: usize, tm: IrqTriggerMode, pol: IrqPolarity) -> DeviceResult {
        let gsi = gsi as u32;
        self.with_ioapic(gsi, |apic| {
            let level = matches!(tm, IrqTriggerMode::Level);
            apic.configure(gsi, tm, pol, LocalApic::bsp_id());
            self.level_lines.set(gsi as usize, level);
            // A line configured after its handler was registered.
            let vector = apic.get_vector(gsi) as usize;
            if self.manager_ioapic.lock().get(vector).is_some() {
                self.late_eoi.set(vector, level);
            }
            Ok(())
        })
    }

    fn register_handler(&self, gsi: usize, handler: IrqHandler) -> DeviceResult {
        let gsi32 = gsi as u32;
        if self.ioapic_list.find(gsi32).is_some() {
            // Interrupción gestionada por IOAPIC (IRQ legacy/PCI-INTx).
            self.with_ioapic(gsi32, |apic| {
                let vector = apic.get_vector(gsi32) as _;
                let vector = self
                    .manager_ioapic
                    .lock()
                    .register_handler(vector, handler)? as u8;
                self.late_eoi
                    .set(vector as usize, self.level_lines.get(gsi));
                apic.map_vector(gsi32, vector);
                Ok(())
            })
        } else {
            // No hay IOAPIC para este GSI → es un vector MSI.
            // El hardware escribe el vector directamente en el LAPIC,
            // así que registramos el handler en manager_ioapic.table[gsi]
            // sin pasar por el IOAPIC.
            //
            // The number has to be checked here rather than left to the
            // manager: `register_handler(0)` means *allocate one*, so a caller
            // that asked for vector zero -- which is not a vector at all, the
            // space starts at `X86_INT_BASE` -- was told `Ok` and given a
            // different vector, with nothing to tell it which.
            if !IOAPIC_IRQ_RANGE.contains(&gsi) {
                error!("interrupt vector {gsi} is outside the MSI vector range");
                return Err(DeviceError::InvalidParam);
            }
            let mut manager = self.manager_ioapic.lock();
            // A vector the bus reserved is taken already: its handler goes
            // on it, once.
            if self.reserved.get(gsi) {
                return manager.set_reserved_handler(gsi, handler);
            }
            manager.register_handler(gsi, handler).map(|_| ())
        }
    }

    fn unregister(&self, gsi: usize) -> DeviceResult {
        // `register_handler` takes both kinds and this took only one: an MSI
        // vector has no I/O APIC, so every attempt to release one answered
        // `InvalidParam` and left the handler in the table with its vector
        // still allocated. Both callers throw that answer away -- the NIC and
        // GPU teardown path (`msi_mask_and_unregister`) with `let _ =`, and
        // `zx_interrupt_destroy` by turning it into `NOT_FOUND` -- so the leak
        // was silent, and the stale handler stays reachable if the vector is
        // raised again.
        if self.is_msi_vector(gsi) {
            let mut manager = self.manager_ioapic.lock();
            // Reserved: the device still has it armed, so it stays taken
            // until the bus releases it (`msi_release_vector`).
            if self.reserved.get(gsi) {
                return manager.clear_handler(gsi);
            }
            return manager.unregister_handler(gsi);
        }
        let gsi = gsi as u32;
        self.with_ioapic(gsi, |apic| {
            let vector = apic.get_vector(gsi) as _;
            self.manager_ioapic.lock().unregister_handler(vector)?;
            self.late_eoi.set(vector, false);
            apic.map_vector(gsi, 0);
            Ok(())
        })
    }

    fn msi_alloc_block(&self, requested_irqs: usize) -> DeviceResult<Range<usize>> {
        // A device's MSI capability is where this count comes from, so neither
        // end of it is ours to trust. Zero rounded up to one and handed back a
        // vector to a caller that had asked for none; and a count with no next
        // power of two panicked the kernel in a debug build.
        if requested_irqs == 0 {
            return Err(DeviceError::InvalidParam);
        }
        let alloc_size = requested_irqs
            .checked_next_power_of_two()
            .ok_or(DeviceError::InvalidParam)?;
        let start = self.manager_ioapic.lock().alloc_block(alloc_size)?;
        Ok(start..start + alloc_size)
    }

    fn msi_free_block(&self, block: Range<usize>) -> DeviceResult {
        // Must mirror `msi_alloc_block`, which allocates from `manager_ioapic`;
        // freeing to `manager_lapic` leaked the IOAPIC vectors and corrupted the
        // 16-entry LAPIC allocator.
        //
        // And mirror its *shape*: `alloc_block` only ever hands out a run whose
        // length is a power of two, starting at a vector that is a multiple of
        // that length. The allocator underneath keeps no record of where a block
        // began, so a free of any other run is a free it performs -- the vectors
        // named go back into the pool, to be handed to a second device while the
        // first still has an MSI aimed at them, and the rest of the block can
        // never be returned at all.
        //
        // The shape is not proof. A single vector out of a larger block has the
        // shape of a block of one, and only a record of every block's extent
        // would tell those apart. What it does catch is every free of an odd
        // length or from a misaligned vector, which is the shape a caller that
        // lost track of its block produces.
        let len = block.len();
        if !len.is_power_of_two() || !block.start.is_multiple_of(len) {
            error!(
                "{:#x?} is not a block msi_alloc_block could have given",
                block
            );
            return Err(DeviceError::InvalidParam);
        }
        self.manager_ioapic.lock().free_block(block.start, len)
    }

    fn msi_reserve_vector(&self) -> DeviceResult<usize> {
        let mut manager = self.manager_ioapic.lock();
        let vector = manager.reserve_first_free(MSI_RESERVE_RANGE)?;
        self.reserved.set(vector, true);
        Ok(vector)
    }

    fn msi_release_vector(&self, vector: usize) -> DeviceResult {
        let mut manager = self.manager_ioapic.lock();
        if !self.reserved.get(vector) {
            return Err(DeviceError::InvalidParam);
        }
        self.reserved.set(vector, false);
        self.late_eoi.set(vector, false);
        manager.unregister_handler(vector)
    }

    fn msi_register_handler(
        &self,
        block: Range<usize>,
        msi_id: usize,
        handler: IrqHandler,
    ) -> DeviceResult {
        if msi_id < block.len() {
            self.manager_ioapic
                .lock()
                .overwrite_handler(block.start + msi_id, handler)
        } else {
            Err(DeviceError::InvalidParam)
        }
    }

    fn apic_timer_enable(&self) {
        if LocalApic::is_initialized() {
            // SAFETY: this will called only once for every core
            Apic::local_apic().enable_timer();
        }
    }
}

/// Host tests for the x86 interrupt controller.
///
/// What they can reach, and what they cannot. Everything below runs against an
/// `Apic` whose I/O APIC list is empty, because the only way to build one is to
/// let the ACPI tables name its MMIO window, and an I/O APIC's window is an
/// index register and a data register: every one of its registers is read and
/// written through the same four bytes. A buffer of ordinary memory cannot
/// stand in for that -- reading back the redirection table gives whatever was
/// written last, whichever entry it belonged to -- so the branches that program
/// one stay uncovered here and only run on a machine that has one.
///
/// What is left is not the leftovers. An MSI never touches an I/O APIC at all:
/// the device writes the vector straight to the local APIC, which is how every
/// modern disk, network and graphics device on this architecture delivers its
/// interrupts. The vector space they are allocated from, the table their
/// handlers live in, and the dispatch that picks one when an interrupt arrives
/// are exactly what is measured below.
#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{boxed::Box, sync::Arc};
    use core::sync::atomic::{AtomicUsize, Ordering};

    // COSTURA DE TEST (see `Apic::apic_present`). There is no local APIC in
    // this build, so a test says whether to pretend there is one, and the end
    // of interrupt is counted here instead of written to MMIO.
    //
    // PER THREAD, not process-global, which is the convention this crate
    // already keeps for instrumentation (see the note on `extern crate std`
    // in `lib.rs`). A global pair is not honest under a parallel harness: the
    // presence flag is read by `handle_irq`, which half the tests in this file
    // call WITHOUT the crate lock, so while one test had the flag up another
    // thread's dispatch would acknowledge too and inflate the count. The
    // harness runs one test per thread, so a thread-local flag is seen only by
    // the dispatches this test itself makes.
    std::thread_local! {
        pub(super) static TEST_APIC_PRESENT: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
        pub(super) static TEST_EOIS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    }

    /// Runs `body` with a pretend local APIC, and hands back how many ends of
    /// interrupt were written. Takes the crate lock, because both are global
    /// and every other test in this file expects no APIC at all.
    fn counting_eois<R>(body: impl FnOnce(&Apic) -> R) -> (R, usize) {
        let _g = crate::test_globals::LOCK.lock();
        let a = apic();
        TEST_EOIS.with(|n| n.set(0));
        TEST_APIC_PRESENT.with(|f| f.set(true));
        let out = body(&a);
        TEST_APIC_PRESENT.with(|f| f.set(false));
        (out, TEST_EOIS.with(|n| n.get()))
    }

    /// The first vector `msi_alloc_block` can hand out.
    const FIRST: usize = X86_INT_BASE;

    /// A page of zeros wherever the ACPI parser looks: the RSDP signature check
    /// fails there, so the list of I/O APICs comes back empty.
    fn no_acpi(_paddr: PhysAddr) -> VirtAddr {
        static PAGE: spin::Once<usize> = spin::Once::new();
        *PAGE.call_once(|| {
            let page: Box<[u8; 4096]> = Box::new([0; 4096]);
            Box::leak(page).as_ptr() as usize
        })
    }

    fn apic() -> Apic {
        Apic::new(0x1234, no_acpi)
    }

    /// A handler that counts its calls. The counter is leaked so the handler
    /// can outlive the test's frame, as a real one outlives its registration.
    fn counter() -> (IrqHandler, &'static AtomicUsize) {
        let hits: &'static AtomicUsize = Box::leak(Box::new(AtomicUsize::new(0)));
        (
            Arc::new(move || {
                hits.fetch_add(1, Ordering::SeqCst);
            }),
            hits,
        )
    }

    fn nop() -> IrqHandler {
        Arc::new(|| {})
    }

    // ---- the local APIC's own vectors ---------------------------------------

    /// The timer and the IPI are dispatched from the lock-free copy, and it is
    /// the handler that was registered: the first one, since a second
    /// registration on the same vector is refused and must not be published.
    #[test]
    fn a_local_apic_vector_runs_the_handler_registered_on_it() {
        let a = apic();
        let timer = consts::X86_INT_APIC_TIMER;
        let (h, hits) = counter();
        a.register_local_apic_handler(timer, h).unwrap();
        let (other, other_hits) = counter();
        assert!(a.register_local_apic_handler(timer, other).is_err());
        for _ in 0..3 {
            a.handle_irq(timer);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        assert_eq!(other_hits.load(Ordering::SeqCst), 0);
        // A vector nobody registered still finds nothing.
        a.handle_irq(X86_INT_LOCAL_APIC_BASE + 5);
        assert_eq!(hits.load(Ordering::SeqCst), 3);
    }

    // ---- the vectors the PCI bus reserves ---------------------------------

    #[test]
    fn a_reserved_vector_is_nobody_else_s_until_it_is_released() {
        let a = apic();
        let v = a.msi_reserve_vector().unwrap();
        assert_eq!(
            v, MSI_RESERVE_RANGE.start,
            "above the first I/O APIC's lines"
        );
        // Not handed out again, by itself or by a block.
        let w = a.msi_reserve_vector().unwrap();
        assert_ne!(v, w);
        while let Ok(block) = a.msi_alloc_block(1) {
            assert!(!block.contains(&v) && !block.contains(&w));
        }
        // A handler goes on it once; unregistering leaves it taken.
        let (h, hits) = counter();
        a.register_handler(v, h).unwrap();
        assert_eq!(
            a.register_handler(v, nop()),
            Err(DeviceError::AlreadyExists)
        );
        a.handle_irq(v);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        a.unregister(v).unwrap();
        a.handle_irq(v);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "no handler after unregister"
        );
        a.register_handler(v, nop()).unwrap();
        // Released: free for the next device, handler and all gone.
        a.msi_release_vector(v).unwrap();
        assert_eq!(a.msi_release_vector(v), Err(DeviceError::InvalidParam));
        assert_eq!(a.msi_reserve_vector(), Ok(v));
    }

    #[test]
    fn reserving_stops_at_the_local_apic_s_vectors() {
        let a = apic();
        let mut got = alloc::vec::Vec::new();
        while let Ok(v) = a.msi_reserve_vector() {
            got.push(v);
        }
        assert_eq!(got.len(), MSI_RESERVE_RANGE.len());
        assert!(got.iter().all(|v| MSI_RESERVE_RANGE.contains(v)));
        assert!(got.iter().all(|&v| v < X86_INT_LOCAL_APIC_BASE));
    }

    #[test]
    fn a_vector_not_reserved_cannot_be_released() {
        let a = apic();
        a.register_handler(0x60, nop()).unwrap();
        assert_eq!(a.msi_release_vector(0x60), Err(DeviceError::InvalidParam));
        // ...and unregistering it still frees it, as before.
        a.unregister(0x60).unwrap();
        a.register_handler(0x60, nop()).unwrap();
    }

    /// Releasing a reserved vector has to CLEAR its reserved bit, and nothing
    /// measured that it did.
    ///
    /// `a_reserved_vector_is_nobody_else_s_until_it_is_released` looks like it
    /// does -- it releases and then asserts the second release is refused and
    /// the vector can be reserved again -- but **both of those pass by another
    /// route** when the bit is left set: the second release reaches
    /// `unregister_handler`, which answers `InvalidParam` on its own for a
    /// vector with no handler, and the re-reservation comes from the
    /// allocator, which never consults this bitmap. The bit is shadow
    /// bookkeeping, so it has to be read where it is the ONLY thing that
    /// decides.
    ///
    /// It decides two things, and this walks both.
    ///
    /// [`IrqScheme::unregister`] asks it whether the device still has the
    /// vector armed: reserved means `clear_handler`, which keeps the vector
    /// allocated, and not reserved means `unregister_handler`, which gives it
    /// back to the pool. A bit left set after a release therefore **leaks the
    /// vector on every teardown** -- the pool shrinks by one for each device
    /// that comes and goes, and `msi_reserve_vector` runs out with vectors
    /// nothing is using.
    ///
    /// And the guard on `msi_release_vector` itself is what stops a driver
    /// that has already let go from releasing again. Left set, a stale second
    /// release reaches `unregister_handler` and **takes out whatever handler
    /// the vector carries by then**, which is a different device's.
    #[test]
    fn releasing_a_vector_gives_its_reservation_back_and_not_just_its_handler() {
        let a = apic();
        let v = a.msi_reserve_vector().unwrap();
        a.msi_release_vector(v).unwrap();

        // Clear: so the vector is an ordinary free one, and taking it and
        // giving it back returns it to the pool instead of keeping it held.
        a.register_handler(v, nop()).unwrap();
        a.unregister(v).unwrap();
        assert_eq!(
            a.msi_reserve_vector(),
            Ok(v),
            "a released vector that is then unregistered goes back to the pool"
        );
        a.msi_release_vector(v).unwrap();

        // And a stale release cannot reach the handler of whoever holds the
        // vector now.
        let (h, hits) = counter();
        a.register_handler(v, h).unwrap();
        assert_eq!(
            a.msi_release_vector(v),
            Err(DeviceError::InvalidParam),
            "the previous owner already let go"
        );
        a.handle_irq(v);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "a stale release must not take out the new owner's handler"
        );
    }

    /// A handler that records how many ends of interrupt had been written by
    /// the time it ran: that count is the ORDER, which is the whole of what
    /// this file decides about the EOI.
    fn eoi_witness() -> (IrqHandler, &'static AtomicUsize) {
        let seen: &'static AtomicUsize = Box::leak(Box::new(AtomicUsize::new(usize::MAX)));
        (
            Arc::new(move || {
                seen.store(TEST_EOIS.with(|n| n.get()), Ordering::SeqCst);
            }),
            seen,
        )
    }

    /// An ordinary vector is acknowledged exactly once, and BEFORE its handler
    /// runs.
    ///
    /// Nothing measured this, and nothing could: see `Apic::apic_present`. The
    /// order is the point -- an edge or an MSI must be acknowledged on the way
    /// in, because the device has already stopped asserting and a late
    /// acknowledgement only delays the next one.
    #[test]
    fn an_ordinary_vector_is_acknowledged_once_and_before_its_handler() {
        let v = FIRST + 3;
        let ((), eois) = counting_eois(|a| {
            let (h, seen) = eoi_witness();
            a.register_handler(v, h).unwrap();
            a.handle_irq(v);
            assert_eq!(
                seen.load(Ordering::SeqCst),
                1,
                "the end of interrupt is written before the handler, not after"
            );
            a.unregister(v).unwrap();
        });
        assert_eq!(eois, 1, "once, not twice");
    }

    /// The spurious vector is never acknowledged. Intel requires it, and it is
    /// the one rule here that costs nothing to break by accident: the write
    /// would simply acknowledge whatever interrupt is genuinely in service,
    /// retiring somebody else's.
    #[test]
    fn the_spurious_vector_is_never_acknowledged() {
        let ((), eois) = counting_eois(|a| {
            a.handle_irq(consts::X86_INT_APIC_SPURIOUS);
        });
        assert_eq!(eois, 0, "the spurious vector takes no end of interrupt");
    }

    /// The fast path acknowledges once too, and not again on the way out.
    ///
    /// `handle_irq` writes the acknowledgement up front for anything that is
    /// not a level line, and the fast path then writes it again only if the
    /// vector IS one. Dropping that condition sends a second end of interrupt
    /// for every timer tick -- on this machine 250 a second on every CPU, each
    /// retiring an interrupt that was never in service.
    #[test]
    fn the_fast_path_does_not_acknowledge_a_second_time() {
        let ((), eois) = counting_eois(|a| {
            let (h, seen) = eoi_witness();
            a.register_local_apic_handler(consts::X86_INT_APIC_TIMER, h)
                .unwrap();
            a.handle_irq(consts::X86_INT_APIC_TIMER);
            assert_eq!(
                seen.load(Ordering::SeqCst),
                1,
                "the timer is acknowledged before its handler"
            );
        });
        assert_eq!(eois, 1, "and not again after it");
    }

    /// A number outside the vector space is not an MSI, and nothing asked.
    ///
    /// `is_msi_vector` is two halves -- no I/O APIC claims the number, AND the
    /// number is in the vector space -- and with no I/O APIC in this build the
    /// first half is true of everything, so only the second half is live and
    /// it was never read. Without it every number this machine cannot deliver
    /// at all, zero and the exception vectors below `X86_INT_BASE` included,
    /// would be taken for a device's own vector by `unregister` and by
    /// `mask`.
    #[test]
    fn a_number_outside_the_vector_space_is_not_an_msi() {
        let a = apic();
        assert!(
            a.is_msi_vector(X86_INT_BASE),
            "the first vector of the space is one"
        );
        assert!(
            a.is_msi_vector(X86_INT_LOCAL_APIC_BASE - 1),
            "and so is the last"
        );
        assert!(!a.is_msi_vector(0), "zero is not a vector at all");
        assert!(
            !a.is_msi_vector(X86_INT_BASE - 1),
            "nor is an exception vector below the space"
        );
        assert!(
            !a.is_msi_vector(X86_INT_LOCAL_APIC_BASE),
            "nor the local APIC's own vectors"
        );
        assert!(!a.is_msi_vector(0x200), "nor a number past the table");
    }

    // ---- taking a vector and giving it back -------------------------------

    #[test]
    fn a_vector_comes_back_when_its_handler_is_unregistered() {
        // The sequence a driver actually performs: `msi_register_and_unmask`
        // then `msi_mask_and_unregister`. The second half used to answer
        // `InvalidParam` for every MSI vector -- `unregister` only knew how to
        // release a line behind an I/O APIC -- and both callers discard the
        // answer, so the handler stayed in the table with its vector still
        // taken. The GPU boot path runs this on every attempt.
        let a = apic();
        assert_eq!(a.register_handler(FIRST + 0x10, nop()), Ok(()));
        assert_eq!(a.unmask(FIRST + 0x10), Ok(()));
        assert_eq!(a.mask(FIRST + 0x10), Ok(()));
        assert_eq!(a.unregister(FIRST + 0x10), Ok(()));
        // Taken back for real, not just forgotten: the same vector can be had
        // again, which it could not while the allocator still held it.
        assert_eq!(a.register_handler(FIRST + 0x10, nop()), Ok(()));
    }

    #[test]
    fn an_unregistered_vector_stops_being_dispatched() {
        let a = apic();
        let (handler, hits) = counter();
        a.register_handler(FIRST + 1, handler).unwrap();
        a.handle_irq(FIRST + 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        a.unregister(FIRST + 1).unwrap();
        a.handle_irq(FIRST + 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn giving_back_a_vector_nobody_took_is_an_error() {
        let a = apic();
        assert_eq!(a.unregister(FIRST + 2), Err(DeviceError::InvalidParam));
        // Twice over is the same thing: the second is not a free.
        a.register_handler(FIRST + 2, nop()).unwrap();
        assert_eq!(a.unregister(FIRST + 2), Ok(()));
        assert_eq!(a.unregister(FIRST + 2), Err(DeviceError::InvalidParam));
    }

    #[test]
    fn the_same_vector_cannot_go_to_two_devices() {
        let a = apic();
        assert_eq!(a.register_handler(FIRST + 3, nop()), Ok(()));
        assert_eq!(
            a.register_handler(FIRST + 3, nop()),
            Err(DeviceError::AlreadyExists)
        );
    }

    #[test]
    fn a_number_outside_the_vector_space_is_not_a_vector() {
        let a = apic();
        // Zero is the one that mattered: it is how `IrqManager` is told to pick
        // a vector itself, so it used to answer `Ok` having registered the
        // handler somewhere else, with nothing to tell the caller where.
        assert_eq!(a.register_handler(0, nop()), Err(DeviceError::InvalidParam));
        assert_eq!(a.register_handler(5, nop()), Err(DeviceError::InvalidParam));
        assert_eq!(
            a.register_handler(X86_INT_LOCAL_APIC_BASE, nop()),
            Err(DeviceError::InvalidParam)
        );
        assert_eq!(
            a.register_handler(usize::MAX, nop()),
            Err(DeviceError::InvalidParam)
        );
    }

    #[test]
    fn without_an_io_apic_only_a_vector_is_a_valid_interrupt() {
        let a = apic();
        assert!(a.is_valid_irq(FIRST));
        assert!(a.is_valid_irq(X86_INT_LOCAL_APIC_BASE - 1));
        // The top of the range is the local APIC's own first vector, not a
        // device's.
        assert!(!a.is_valid_irq(X86_INT_LOCAL_APIC_BASE));
        // A legacy ISA line, which needs an I/O APIC to go anywhere.
        assert!(!a.is_valid_irq(5));
    }

    #[test]
    fn masking_an_msi_vector_is_the_devices_job_not_this_ones() {
        let a = apic();
        // Nothing to mask at this end -- the device holds the mask bit -- but
        // saying so is not the same as refusing.
        assert_eq!(a.mask(FIRST + 4), Ok(()));
        assert_eq!(a.unmask(FIRST + 4), Ok(()));
        // A number that is not a vector and has no I/O APIC is still refused.
        assert_eq!(a.mask(5), Err(DeviceError::InvalidParam));
        assert_eq!(a.unmask(5), Err(DeviceError::InvalidParam));
        assert_eq!(
            a.configure(5, IrqTriggerMode::Edge, IrqPolarity::ActiveHigh),
            Err(DeviceError::InvalidParam)
        );
    }

    // ---- blocks of vectors ------------------------------------------------

    #[test]
    fn a_block_is_rounded_up_to_a_power_of_two_and_aligned_to_itself() {
        let a = apic();
        let block = a.msi_alloc_block(3).unwrap();
        assert_eq!(block.len(), 4);
        assert_eq!(block.start % 4, 0);
        assert!(block.start >= FIRST);
        // MSI addresses a block by its base vector plus a small index, so the
        // vectors have to be next to each other.
        let second = a.msi_alloc_block(2).unwrap();
        assert_eq!(second.len(), 2);
        assert!(second.start >= block.end || second.end <= block.start);
    }

    #[test]
    fn a_block_of_no_vectors_is_not_a_block() {
        let a = apic();
        // Rounding zero up gave one, so a device whose capability asked for no
        // interrupts was handed a vector anyway.
        assert_eq!(a.msi_alloc_block(0), Err(DeviceError::InvalidParam));
    }

    #[test]
    fn a_count_with_no_next_power_of_two_is_an_error_not_a_panic() {
        let a = apic();
        // Straight out of a device's MSI-X capability. `next_power_of_two`
        // overflows here, which is a panic in a debug kernel.
        assert_eq!(
            a.msi_alloc_block(usize::MAX),
            Err(DeviceError::InvalidParam)
        );
        assert_eq!(
            a.msi_alloc_block((usize::MAX >> 1) + 2),
            Err(DeviceError::InvalidParam)
        );
    }

    #[test]
    fn a_block_given_back_can_be_had_again() {
        let a = apic();
        let block = a.msi_alloc_block(4).unwrap();
        assert_eq!(a.msi_free_block(block.clone()), Ok(()));
        assert_eq!(a.msi_alloc_block(4).unwrap(), block);
    }

    #[test]
    fn a_free_that_is_not_the_shape_of_a_block_is_refused() {
        let a = apic();
        let block = a.msi_alloc_block(4).unwrap();
        // Three vectors is not a length any block has, and a pair starting one
        // past the base is not where any pair starts. Both used to go straight
        // through to the allocator.
        assert_eq!(
            a.msi_free_block(block.start..block.start + 3),
            Err(DeviceError::InvalidParam)
        );
        assert_eq!(
            a.msi_free_block(block.start + 1..block.start + 3),
            Err(DeviceError::InvalidParam)
        );
        // An empty range is not a block either, nor a backwards one, which
        // measures as empty.
        assert_eq!(
            a.msi_free_block(block.start..block.start),
            Err(DeviceError::InvalidParam)
        );
        assert_eq!(
            a.msi_free_block(block.end..block.start),
            Err(DeviceError::InvalidParam)
        );
        // And none of that disturbed the block itself.
        assert_eq!(a.msi_free_block(block.clone()), Ok(()));
        assert_eq!(a.msi_alloc_block(4).unwrap(), block);
    }

    #[test]
    fn a_run_that_was_never_one_block_is_refused() {
        // The length on its own is what refuses this one. Six vectors starting
        // at a multiple of six look aligned, and every one of them is taken, so
        // the allocator underneath would hand all six back -- two devices'
        // blocks released by a caller that owned one of them, and the vectors
        // of the other free to be given away while its MSIs still point here.
        let a = apic();
        let first = a.msi_alloc_block(4).unwrap();
        let second = a.msi_alloc_block(4).unwrap();
        let third = a.msi_alloc_block(4).unwrap();
        assert_eq!((second.start, third.start), (first.end, second.end));
        let run = second.start..second.start + 6;
        assert_eq!(run.start % run.len(), 0, "the run has to look aligned");
        assert_eq!(a.msi_free_block(run), Err(DeviceError::InvalidParam));
        // Both blocks came through it untouched.
        assert_eq!(a.msi_free_block(second.clone()), Ok(()));
        assert_eq!(a.msi_free_block(third), Ok(()));
        assert_eq!(a.msi_alloc_block(4).unwrap(), second);
    }

    #[test]
    fn one_vector_out_of_a_block_still_slips_through() {
        // Recorded, not endorsed. A single vector has the shape of a block of
        // one, so the check cannot see that this one came out of the middle of
        // a live block of four. Telling them apart needs a record of every
        // block's extent, which nothing here keeps. No caller does it today --
        // the PCI layer frees exactly the range it was handed -- and this test
        // is here so that whoever closes the hole finds out that they did.
        let a = apic();
        let block = a.msi_alloc_block(4).unwrap();
        assert_eq!(a.msi_free_block(block.start + 1..block.start + 2), Ok(()));
        // Here is what it costs, and why it is worth closing: that vector is
        // back in the pool while the device still has an MSI aimed at it, and
        // the block it came from can no longer be given back.
        assert_eq!(
            a.msi_free_block(block.clone()),
            Err(DeviceError::InvalidParam)
        );
    }

    #[test]
    fn a_block_that_was_never_allocated_is_not_freed() {
        let a = apic();
        assert_eq!(
            a.msi_free_block(FIRST + 0x40..FIRST + 0x42),
            Err(DeviceError::InvalidParam)
        );
        let block = a.msi_alloc_block(2).unwrap();
        a.msi_free_block(block.clone()).unwrap();
        assert_eq!(a.msi_free_block(block), Err(DeviceError::InvalidParam));
    }

    #[test]
    fn the_vector_space_runs_out_rather_than_handing_one_out_twice() {
        let a = apic();
        let mut blocks = alloc::vec::Vec::new();
        while let Ok(block) = a.msi_alloc_block(8) {
            for other in &blocks {
                let other: &Range<usize> = other;
                assert!(block.start >= other.end || block.end <= other.start);
            }
            assert!(block.start >= FIRST && block.end <= X86_INT_LOCAL_APIC_BASE);
            blocks.push(block);
        }
        // 0x20..0xf0 is 208 vectors, so 26 blocks of eight.
        assert_eq!(blocks.len(), (X86_INT_LOCAL_APIC_BASE - FIRST) / 8);
    }

    #[test]
    fn an_msi_handler_answers_only_its_own_vector() {
        let a = apic();
        let block = a.msi_alloc_block(4).unwrap();
        let (handler, hits) = counter();
        assert_eq!(a.msi_register_handler(block.clone(), 2, handler), Ok(()));
        a.handle_irq(block.start + 2);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        for other in [block.start, block.start + 1, block.start + 3] {
            a.handle_irq(other);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn an_msi_id_past_the_end_of_its_block_is_an_error() {
        let a = apic();
        let block = a.msi_alloc_block(2).unwrap();
        let next = a.msi_alloc_block(2).unwrap();
        assert_eq!(next.start, block.end);
        assert_eq!(a.msi_register_handler(block.clone(), 1, nop()), Ok(()));
        // One past the end is the first vector of the block next door, which
        // belongs to another device. Nothing further down would object: that
        // vector is allocated, so overwriting its handler is a thing the table
        // will do. This guard is the whole of what stops it.
        let (handler, hits) = counter();
        assert_eq!(
            a.msi_register_handler(block, 2, handler),
            Err(DeviceError::InvalidParam)
        );
        a.handle_irq(next.start);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    // ---- dispatch ---------------------------------------------------------

    /// Two local-APIC vectors at once, because the fast path's slot
    /// arithmetic cannot be wrong with only one.
    ///
    /// `LapicSlots` is a lock-free cache in front of `manager_lapic`, and
    /// `handle_irq` falls back to the manager whenever the cache answers
    /// `None`. That fallback is what hides a wrong slot: publish a handler one
    /// slot over, or read one slot over, and with a single handler registered
    /// the cache simply MISSES and the authoritative table answers correctly,
    /// so the interrupt is still delivered and no test can tell. Every test
    /// here registered exactly one local-APIC vector (the timer), so both
    /// off-by-ones survived.
    ///
    /// With two of them published the miss stops being a miss: reading the
    /// neighbouring slot finds the NEIGHBOUR'S handler and runs it, which on
    /// this machine means the timer tick arriving at the APIC error handler,
    /// or the reverse, at 250 Hz on every CPU.
    #[test]
    fn two_local_apic_vectors_each_answer_their_own_and_not_the_neighbours() {
        let a = apic();
        let (timer, timer_hits) = counter();
        let (err, err_hits) = counter();
        a.register_local_apic_handler(consts::X86_INT_APIC_TIMER, timer)
            .unwrap();
        a.register_local_apic_handler(consts::X86_INT_APIC_ERROR, err)
            .unwrap();
        // Adjacent slots: the timer is the first after the spurious vector and
        // the error the second, so an off-by-one in either direction lands on
        // the other.
        assert_eq!(
            consts::X86_INT_APIC_ERROR - consts::X86_INT_APIC_TIMER,
            1,
            "the two are neighbours, which is what makes this measure"
        );

        a.handle_irq(consts::X86_INT_APIC_TIMER);
        assert_eq!(
            (
                timer_hits.load(Ordering::SeqCst),
                err_hits.load(Ordering::SeqCst)
            ),
            (1, 0),
            "the timer's interrupt is the timer's"
        );
        a.handle_irq(consts::X86_INT_APIC_ERROR);
        assert_eq!(
            (
                timer_hits.load(Ordering::SeqCst),
                err_hits.load(Ordering::SeqCst)
            ),
            (1, 1),
            "and the error's is the error's"
        );
    }

    #[test]
    fn a_device_vector_and_a_local_apic_vector_do_not_share_a_slot() {
        // Two tables, one numbering space: the local APIC's vectors start where
        // the device vectors stop, and the slot inside the second table is the
        // vector minus that base. Confusing the two would deliver the timer's
        // interrupt to a device driver.
        let a = apic();
        let (device, device_hits) = counter();
        let (timer, timer_hits) = counter();
        a.register_handler(FIRST + 1, device).unwrap();
        a.register_local_apic_handler(consts::X86_INT_APIC_TIMER, timer)
            .unwrap();

        a.handle_irq(FIRST + 1);
        assert_eq!(
            (
                device_hits.load(Ordering::SeqCst),
                timer_hits.load(Ordering::SeqCst)
            ),
            (1, 0)
        );
        a.handle_irq(consts::X86_INT_APIC_TIMER);
        assert_eq!(
            (
                device_hits.load(Ordering::SeqCst),
                timer_hits.load(Ordering::SeqCst)
            ),
            (1, 1)
        );
    }

    #[test]
    fn the_spurious_vector_takes_no_handler() {
        let a = apic();
        // Its slot number is zero, which is how `IrqManager` is told to choose
        // a slot itself: the handler went somewhere else and the caller was
        // told `Ok`. And `handle_irq` does not dispatch this vector in any
        // case, because Intel requires it not to be acknowledged.
        assert_eq!(
            a.register_local_apic_handler(consts::X86_INT_APIC_SPURIOUS, nop()),
            Err(DeviceError::InvalidParam)
        );
        // The slot it would have taken is still free for the vector that owns it.
        let (timer, hits) = counter();
        a.register_local_apic_handler(consts::X86_INT_APIC_TIMER, timer)
            .unwrap();
        a.handle_irq(consts::X86_INT_APIC_SPURIOUS);
        a.handle_irq(consts::X86_INT_APIC_TIMER);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_vector_below_the_local_apic_base_is_not_a_local_apic_vector() {
        let a = apic();
        assert_eq!(
            a.register_local_apic_handler(0x10, nop()),
            Err(DeviceError::InvalidParam)
        );
        assert_eq!(
            a.register_local_apic_handler(X86_INT_LOCAL_APIC_BASE - 1, nop()),
            Err(DeviceError::InvalidParam)
        );
        // The table holds sixteen; past its end there is no slot to take.
        assert_eq!(
            a.register_local_apic_handler(X86_INT_LOCAL_APIC_BASE + 16, nop()),
            Err(DeviceError::InvalidParam)
        );
    }

    #[test]
    fn an_interrupt_with_no_handler_is_reported_rather_than_fatal() {
        // The vector comes from the hardware, not from us, so nothing here is
        // in a position to insist it is one we know.
        let a = apic();
        a.handle_irq(FIRST);
        a.handle_irq(consts::X86_INT_APIC_SPURIOUS);
        a.handle_irq(consts::X86_INT_APIC_ERROR);
        a.handle_irq(X86_INT_LOCAL_APIC_BASE + 15);
        a.handle_irq(0x1ff);
        a.handle_irq(usize::MAX);
    }

    #[test]
    fn the_local_apic_is_not_touched_when_it_was_never_brought_up() {
        // Every entry point that would write the local APIC's registers asks
        // first, which is what makes the rest of this module measurable on a
        // machine whose local APIC belongs to another operating system.
        assert!(!Apic::local_apic_ready());
        let a = apic();
        a.apic_timer_enable();
        Apic::send_ipi_to(0x40, 1);
        Apic::send_init_ipi(1);
        Apic::send_sipi(0x8, 1);
        Apic::send_nmi_all_others();
        Apic::send_nmi_to(1);
        a.handle_irq(FIRST);
    }

    #[test]
    fn a_bit_is_kept_for_each_of_256_numbers_and_none_beyond() {
        let bits = Bits::default();
        for n in [0, 63, 64, 255] {
            assert!(!bits.get(n));
            bits.set(n, true);
            assert!(bits.get(n));
        }
        assert!(!bits.get(1) && !bits.get(65) && !bits.get(254));
        bits.set(64, false);
        assert!(!bits.get(64) && bits.get(63) && bits.get(255));
        bits.set(256, true);
        assert!(!bits.get(256));
    }
}
