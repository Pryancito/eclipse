//! Fences signalled by the GPU's nonstall interrupt, as nouveau signals
//! them on Linux.
//!
//! nouveau (`gv100_fence_emit32`) ends every fence with a host semaphore
//! RELEASE (WFI) followed by `NON_STALL_INTERRUPT`. The host latches the
//! nonstall leaf of the channel's engine in the CPU interrupt tree, the MSI
//! fires, the ISR (`nvkm_inth` on the runlist's nonstall vector) clears it
//! and signals the fence's event, and the waiters wake. No polling.
//!
//! Here the ring's fence slot carries the same two methods
//! ([`notify_words`], right behind the release in its 32-byte slot), and the
//! GPU's MSI, which until now was only on for the console GPU's GSP boot,
//! stays on with the nonstall subtree enabled at the top level (the RM does
//! that, `eclipse_rm_frontend_fence_irq`). The stall subtree stays off and
//! polled: nothing this ISR cannot clear can keep the line up.
//!
//! The ISR ([`FenceIrq::fired`], on the interrupt thread of `udrv-nvidia`)
//! does what Linux's rm_isr does for a nonstall interrupt handled lockless,
//! in registers only, without the RM's gate (a GSP RPC holds it for
//! milliseconds, and a fence waiter needs nothing from the RM):
//!
//! 1. reads every nonstall leaf with its enable, and clears what is pending;
//! 2. re-arms: the subtree's top-level enable off and on, then the MSI
//!    (`kbifCheckAndRearmMSI`: NV_PCFG + NV_XVE_CYA_2 on Turing);
//! 3. tells the kernel, which resolves the pending fences and wakes every
//!    parked waiter (`syncobj::fence_irq`);
//! 4. hands the cleared leaves to the RM for their notification records
//!    (CUDA's OS events), now if the gate is free, else to the next look.
//!
//! On by default wherever the driver runs, which is only on a machine with
//! an NVIDIA GPU; `nvidia.fence_irq=off` keeps the old fully polled waits.
//! Every GPU arms its own vector, whatever their number; a GPU that cannot
//! (no MSI, the RM refuses, an interrupt storm) leaves the waits on the poll
//! for the rest of the boot and says why in dmesg.

use super::NvidiaGpu;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use lock::Mutex;
use nvidia_rm_sys::frontend::events::{FenceIrqLayout, FENCE_IRQ_LEAVES, FENCE_IRQ_TOPS};

/// `nvidia.fence_irq`: ON by default, `nvidia.fence_irq=off` turns it off.
static ENABLED: AtomicBool = AtomicBool::new(true);

pub fn set_enabled(v: bool) {
    ENABLED.store(v, Ordering::Relaxed);
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// `NVC46F_NON_STALL_INTERRUPT` (clc46f.h): raise the nonstall interrupt of
/// the channel's engine.
pub(super) const NVC46F_NON_STALL_INTERRUPT: u32 = 0x20;

/// The two words a fence slot carries behind its release when the GPU's
/// fence interrupt is armed: `NON_STALL_INTERRUPT(0)`, as nouveau's
/// `gv100_fence_emit32` and the RM's own CE scrubber end a fence.
pub(super) fn notify_words() -> [u32; 2] {
    [
        super::super::nouveau_uapi::push_hdr(0, NVC46F_NON_STALL_INTERRUPT, 1),
        0,
    ]
}

/// Interrupts in one second past which the source is taken for a storm (a
/// leaf the ISR cannot clear) and the interrupt is given up. A desktop
/// frame raises a few; `vblank_mode=0` gears at 6000 FPS stays far below.
const STORM_PER_SEC: u32 = 200_000;

/// Where the interrupt of one GPU is served.
pub(super) struct FenceIrq {
    bar0: usize,
    vector: usize,
    instance: u32,
    layout: FenceIrqLayout,
    /// Shared with [`Slot::emit`]: cleared when this gives the interrupt up,
    /// so the ring stops asking for it.
    emit: Arc<AtomicBool>,
    off: AtomicBool,
    fired: AtomicU64,
    cleared: AtomicU64,
    window_start_us: AtomicU64,
    window_count: AtomicU32,
}

impl FenceIrq {
    fn rd(&self, off: u32) -> u32 {
        // SAFETY: `off` is a register offset the RM handed us, inside BAR0,
        // which `bar0` maps for the driver's lifetime.
        unsafe { core::ptr::read_volatile((self.bar0 + off as usize) as *const u32) }
    }

    fn wr(&self, off: u32, v: u32) {
        // SAFETY: as `rd`.
        unsafe { core::ptr::write_volatile((self.bar0 + off as usize) as *mut u32, v) }
    }

    /// The top-level enables of the nonstall subtree off and back on: what
    /// makes the tree raise the MSI again for a leaf still (or newly)
    /// pending (`intrRetriggerTopLevel_TU102`), then the MSI's own re-arm.
    fn rearm(&self) {
        for t in 0..FENCE_IRQ_TOPS {
            let mask = self.layout.top_mask[t];
            if mask != 0 {
                self.wr(self.layout.top_en_clear[t], mask);
                self.wr(self.layout.top_en_set[t], mask);
            }
        }
        if self.layout.msi_rearm_reg != 0 {
            self.wr(self.layout.msi_rearm_reg, 0);
        }
    }

    /// One MSI of this GPU.
    pub(super) fn fired(&self) {
        if self.off.load(Ordering::Acquire) {
            return;
        }
        self.fired.fetch_add(1, Ordering::Relaxed);
        let now = unsafe { crate::bus::drivers_timer_now_as_micros() };
        if now.wrapping_sub(self.window_start_us.load(Ordering::Relaxed)) >= 1_000_000 {
            self.window_start_us.store(now, Ordering::Relaxed);
            self.window_count.store(0, Ordering::Relaxed);
        }
        if self.window_count.fetch_add(1, Ordering::Relaxed) + 1 > STORM_PER_SEC {
            self.give_up("more than 200000 interrupts in one second (a leaf that will not clear?)");
            return;
        }
        let mut stashed = false;
        let n = (self.layout.leaf_count as usize).min(FENCE_IRQ_LEAVES);
        for i in 0..n {
            let leaf = self.rd(self.layout.leaf_reg[i]);
            if leaf == u32::MAX {
                // A GPU gone from the bus reads all ones.
                self.give_up("its registers read 0xffffffff (GPU fell off the bus?)");
                return;
            }
            let pending = leaf & self.rd(self.layout.leaf_en_set_reg[i]);
            if pending != 0 {
                // Write-one-to-clear, before anyone is told: a fence that
                // lands after this raises its own interrupt.
                self.wr(self.layout.leaf_reg[i], pending);
                nvidia_rm_sys::frontend::events::stash_nonstall(
                    self.instance,
                    self.layout.leaf_idx[i],
                    pending,
                );
                stashed = true;
            }
        }
        self.rearm();
        if stashed {
            self.cleared.fetch_add(1, Ordering::Relaxed);
        }
        crate::scheme::syncobj::fence_irq(true);
        if stashed {
            // CUDA's OS events, if the RM is free; else the next look does it.
            let _ = nvidia_rm_sys::frontend::events::service_stashed();
        }
    }

    /// Stop: the subtree off at the top, the MSI masked, the ring no longer
    /// asks for it, and the kernel's waiters back on the poll.
    fn give_up(&self, why: &str) {
        if self.off.swap(true, Ordering::AcqRel) {
            return;
        }
        self.emit.store(false, Ordering::Release);
        for t in 0..FENCE_IRQ_TOPS {
            let mask = self.layout.top_mask[t];
            if mask != 0 {
                self.wr(self.layout.top_en_clear[t], mask);
            }
        }
        crate::net::msi_mask(self.vector);
        crate::scheme::syncobj::fence_irq(false);
        crate::klog_warn!(
            "[fence-irq] GPU instance {}: interrupt given up after {} interrupts: {} -- fence waits poll again",
            self.instance,
            self.fired.load(Ordering::Relaxed),
            why
        );
    }

    fn line(&self) -> alloc::string::String {
        alloc::format!(
            "fence irq: vector {} {} interrupts ({} with a leaf cleared), msi {}{}",
            self.vector,
            self.fired.load(Ordering::Relaxed),
            self.cleared.load(Ordering::Relaxed),
            match self.layout.msi_kind {
                1 => "MSI",
                2 => "MSI-X",
                _ => "?",
            },
            if self.off.load(Ordering::Relaxed) {
                ", GIVEN UP"
            } else {
                ""
            }
        )
    }
}

/// The fence interrupt of one [`NvidiaGpu`].
pub(super) struct Slot {
    /// 0 not tried, 1 being armed or armed, 2 not available.
    state: AtomicU8,
    /// Whether the ring's fence slots carry [`notify_words`].
    emit: Arc<AtomicBool>,
    irq: Mutex<Option<Arc<FenceIrq>>>,
}

impl Slot {
    pub(super) fn new() -> Slot {
        Slot {
            state: AtomicU8::new(0),
            emit: Arc::new(AtomicBool::new(false)),
            irq: Mutex::new(None),
        }
    }

    /// Whether a fence released on this GPU now raises the interrupt.
    pub(super) fn emits(&self) -> bool {
        self.emit.load(Ordering::Acquire)
    }

    /// For `/proc/gpudbg`.
    pub(super) fn line(&self) -> alloc::string::String {
        match (&*self.irq.lock(), self.state.load(Ordering::Relaxed)) {
            (Some(irq), _) => irq.line(),
            (None, 0) if !enabled() => "fence irq: off (nvidia.fence_irq=off)".into(),
            (None, 0) => "fence irq: not armed yet (no direct-submit channel)".into(),
            (None, _) => "fence irq: not available on this GPU (see dmesg [fence-irq])".into(),
        }
    }
}

impl NvidiaGpu {
    /// Turn this GPU's fence interrupt on, once: the first time one of its
    /// channels goes to direct submission, outside every lock of the ring
    /// (this enters the RM).
    ///
    /// Only for the driver in a process (`udrv-nvidia`), whose interrupt
    /// handler runs on a thread; the kernel's own driver keeps polling.
    pub(super) fn arm_fence_irq<T>(&self, device_instance: u32, prepared: T) -> Option<T> {
        // Outside the ring's slot lock, as the prepare: this enters the RM.
        self.arm_fence_irq_once(device_instance);
        Some(prepared)
    }

    /// The release of a fence slot is `len` words at `stream_va`; with the
    /// fence interrupt on, [`notify_words`] go right behind it when the
    /// `slot_bytes` slot has room. The words the slot now holds.
    pub(super) fn fence_notify(&self, stream_va: usize, len: usize, slot_bytes: u32) -> usize {
        if !self.fence_irq.emits() || (len + 2) * 4 > slot_bytes as usize {
            return len;
        }
        for (i, w) in notify_words().iter().enumerate() {
            // SAFETY: inside the slot, checked above; the caller owns it.
            unsafe { core::ptr::write_volatile((stream_va as *mut u32).add(len + i), *w) };
        }
        len + 2
    }

    fn arm_fence_irq_once(&self, device_instance: u32) {
        if !cfg!(feature = "process") || !enabled() {
            return;
        }
        if self
            .fence_irq
            .state
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let unavailable = |why: alloc::string::String| {
            self.fence_irq.state.store(2, Ordering::Release);
            crate::scheme::syncobj::fence_irq(false);
            crate::klog_warn!(
                "[fence-irq] GPU instance {}: no fence interrupt: {} -- fence waits poll as before",
                device_instance,
                why
            );
        };
        let vector = self.msi_vector.load(Ordering::Relaxed);
        if vector == usize::MAX {
            unavailable("the GPU has no MSI vector".into());
            return;
        }
        let layout = match nvidia_rm_sys::frontend::events::fence_irq(device_instance, true) {
            Ok(l) => l,
            Err(status) => {
                unavailable(alloc::format!(
                    "the RM did not enable the nonstall tree (NV_STATUS {:#x})",
                    status
                ));
                return;
            }
        };
        if layout.leaf_count == 0 || layout.top_mask == [0; FENCE_IRQ_TOPS] {
            let _ = nvidia_rm_sys::frontend::events::fence_irq(device_instance, false);
            unavailable("the RM reports no nonstall leaves".into());
            return;
        }
        let irq = Arc::new(FenceIrq {
            bar0: self._bar0,
            vector,
            instance: device_instance,
            layout,
            emit: self.fence_irq.emit.clone(),
            off: AtomicBool::new(false),
            fired: AtomicU64::new(0),
            cleared: AtomicU64::new(0),
            window_start_us: AtomicU64::new(0),
            window_count: AtomicU32::new(0),
        });
        let served = irq.clone();
        let handler: crate::scheme::IrqHandler = Arc::new(move || served.fired());
        if !crate::net::msi_register_and_unmask(vector, handler) {
            let _ = nvidia_rm_sys::frontend::events::fence_irq(device_instance, false);
            unavailable(alloc::format!("vector {} could not be registered", vector));
            return;
        }
        *self.fence_irq.irq.lock() = Some(irq.clone());
        // A leaf that latched while the subtree was masked, or before the
        // handler was in: serve it now, which also re-arms.
        irq.fired();
        self.fence_irq.emit.store(true, Ordering::Release);
        crate::klog_info!(
            "[fence-irq] GPU instance {}: fences signal by the nonstall interrupt (vector {}, {} leaves, top {:#x}/{:#x}, msi {} rearm {:#x}, GSP nonstall vector {} left out) -- nvidia.fence_irq=off to poll",
            device_instance,
            vector,
            layout.leaf_count,
            layout.top_mask[0],
            layout.top_mask[1],
            layout.msi_kind,
            layout.msi_rearm_reg,
            layout.gsp_vector as i32
        );
    }
}

/// `/proc/gpudbg`: each GPU's fence interrupt, a line each.
pub(in crate::display) fn lines() -> alloc::string::String {
    let gpus: alloc::vec::Vec<Arc<NvidiaGpu>> = super::NVIDIA_GPUS.lock().clone();
    let mut s = alloc::string::String::new();
    for g in gpus {
        s.push_str(&alloc::format!(
            "[gpudbg]  {:02x}:{:02x}.0 {}\n",
            g.pci_bus,
            g.pci_device,
            g.fence_irq.line()
        ));
    }
    s
}

#[cfg(test)]
mod tests;
