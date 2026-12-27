//! Where the bytes of a range of managed memory are: in its system pages, or
//! in the video memory of the GPU a prefetch (`cudaMemPrefetchAsync`) sent
//! them to.
//!
//! A range moves in blocks of 2 MiB, as UVM's `uvm_va_block_t`. One that is
//! away has video memory of its own, which the GPU maps in place of the
//! system pages. Those stay the range's, pinned, so a block can always come
//! back; what a prefetch buys is the GPU's bandwidth to it, not free system
//! memory. The CPU maps the range through a [`Watched`] object, and
//! [`Blocks`] is its keeper: a block about to leave is taken from the page
//! tables, and whatever touches it then, a fault or the kernel reading for
//! a system call, brings it back first.
//!
//! Moving one is the RM's work (`nvctl::uvm_move_block`), done with the GPU
//! VA space's channels stopped: the GPU's own faults are not handled here,
//! so it must never find the range unmapped. For the same reason only a
//! range mapped on a single GPU moves. Another GPU would have to reach the
//! block in the first one's video memory, or fault on it.
//!
//! A fault takes the lock here and then the RM's gate, never the VA space's
//! lock, whose holder may be waiting for either.

use super::events::{now, Cause, Gpu, Listeners, Migration};
use super::*;
use core::sync::atomic::{AtomicU64, AtomicUsize};
use zircon_object::vm::{Keeper, Watched};
use zircon_object::{ZxError, ZxResult};

/// `UVM_VA_BLOCK_SIZE`.
pub(super) const BLOCK: u64 = 2 << 20;
/// What a block's ends must be aligned to: a video memory page as the range's
/// virtual object can map it, which one that is not aligned maps in 4 KiB
/// pages only.
const VIDEO_PAGE: u64 = 64 << 10;

/// The kernel heap a block needs free to leave: far more than its move takes,
/// so that a prefetch stops long before the heap is short for everybody.
const HEAP_ROOM: usize = 64 << 20;

/// The range on the one GPU its blocks go to and come from.
#[derive(Clone)]
pub(super) struct OnGpu {
    pub(super) ctl: CtlOpen,
    pub(super) who: Who,
    pub(super) h_client: u32,
    pub(super) h_device: u32,
    pub(super) h_va_space: u32,
    /// The range's system pages there, and its virtual object.
    pub(super) map: MemoryMapping,
    /// The GPU's name for a profiler.
    pub(super) gpu: Gpu,
}

#[derive(Default)]
struct State {
    /// The GPU the blocks away are on. Only looked at while there are some.
    gpu: Option<OnGpu>,
    /// The blocks away, by number, with the handle of their video memory.
    away: BTreeMap<u64, u32>,
    /// A move went wrong in a way the next one could too: none leaves again.
    settled: bool,
}

/// The blocks of the range `[base, end)`.
pub(super) struct Blocks {
    rm: Arc<dyn Rm>,
    base: u64,
    end: u64,
    /// Blocks away or leaving. Raised before a block is taken from the page
    /// tables, with the state locked, and read without it.
    away: AtomicUsize,
    /// Pins on the pages by somebody else, who reaches them by address. One
    /// is taken with the state locked, so no block leaves meanwhile.
    pins: AtomicUsize,
    state: spin::Mutex<State>,
    listeners: Arc<Listeners>,
    /// What a profiler is told of the range beside its moves: its range
    /// group and its preferred location. A leaf.
    policy: Mutex<(u64, Option<Uuid>)>,
}

impl Blocks {
    pub(super) fn new(
        rm: Arc<dyn Rm>,
        listeners: Arc<Listeners>,
        base: u64,
        end: u64,
    ) -> Arc<Blocks> {
        Arc::new(Blocks {
            rm,
            base,
            end,
            away: AtomicUsize::new(0),
            pins: AtomicUsize::new(0),
            state: spin::Mutex::new(State::default()),
            listeners,
            policy: Mutex::new((managed::RANGE_GROUP_NONE, None)),
        })
    }

    /// The range's group and preferred location from now on.
    pub(super) fn set_policy(&self, range_group: u64, preferred: Option<Uuid>) {
        *self.policy.lock() = (range_group, preferred);
    }

    /// A block that moved, told to who listens.
    fn tell(&self, gpu: Gpu, to_gpu: bool, cause: Cause, (address, bytes): (u64, u64), began: u64) {
        let range_group = self.policy.lock().0;
        self.listeners.migrated(&Migration {
            gpu,
            to_gpu,
            cause,
            address,
            bytes,
            began,
            range_group,
        });
    }

    /// The state, waited for while answering the other CPUs: its holder may
    /// be waiting for this one to drop a TLB entry, and a fault taken by the
    /// kernel runs with interrupts off.
    fn lock(&self) -> spin::MutexGuard<'_, State> {
        loop {
            if let Some(state) = self.state.try_lock() {
                return state;
            }
            lock::pump();
            core::hint::spin_loop();
        }
    }

    /// Block `n`: its first byte and its length, the part of it in the range.
    fn block(&self, n: u64) -> (u64, u64) {
        let start = (n * BLOCK).max(self.base);
        (start, ((n + 1) * BLOCK).min(self.end) - start)
    }

    /// Send the blocks that `[from, to)`, in the range, touches to `gpu`,
    /// those that are not there yet. `watched` is what the CPU maps. One the
    /// GPU has no memory for stays, with those after it: a prefetch is
    /// advice, and they are where every processor reaches them.
    pub(super) fn send(&self, watched: &Watched, gpu: &OnGpu, from: u64, to: u64) {
        if !self.base.is_multiple_of(VIDEO_PAGE) || !self.end.is_multiple_of(VIDEO_PAGE) {
            return;
        }
        let Some((_open, by)) = gpu.ctl.caller(gpu.who) else {
            return;
        };
        for n in from / BLOCK..to.div_ceil(BLOCK) {
            // Let go of between blocks, for a CPU that waits for one.
            let mut state = self.lock();
            if state.settled || self.pins.load(Ordering::SeqCst) != 0 {
                return;
            }
            if !self.rm.may_migrate() || !crate::kmem::heap_has_room(HEAP_ROOM) {
                return;
            }
            if state.away.contains_key(&n) {
                continue;
            }
            let (start, length) = self.block(n);
            let h_video = match self
                .rm
                .video_memory(&by, gpu.h_client, gpu.h_device, length)
            {
                Ok(h_video) => h_video,
                Err(status) => return no_video_memory(start, length, status),
            };
            let began = now();
            self.away.fetch_add(1, Ordering::SeqCst);
            watched.hide(
                ((start - self.base) / PAGE_4K) as usize,
                (length / PAGE_4K) as usize,
            );
            let (moved, status) = self.rm.move_block(&by, &self.to_video(gpu, n, h_video));
            if status != NV_OK {
                move_failed("to video memory", start, length, moved, status);
            }
            match moved {
                nvctl::Moved::Done => {
                    state.gpu = Some(gpu.clone());
                    state.away.insert(n, h_video);
                    self.tell(gpu.gpu, true, Cause::User, (start, length), began);
                    first_time(
                        &FIRST_AWAY,
                        "UVM_MIGRATE: the first block of managed memory moved to video memory; the CPU's next touch brings it back",
                    );
                    if status == NV_OK {
                        continue;
                    }
                }
                // It is mapped nowhere on the GPU, but the copy was over, so
                // both memories have the bytes and the CPU still reaches them.
                nvctl::Moved::Not | nvctl::Moved::Lost => {
                    self.rm.free(&by, gpu.h_client, h_video);
                    self.away.fetch_sub(1, Ordering::SeqCst);
                }
                // The copy engine may still write there: never given back.
                nvctl::Moved::Busy => {
                    self.away.fetch_sub(1, Ordering::SeqCst);
                }
            }
            state.settled = true;
            return;
        }
    }

    /// Bring back every block `[from, to)` touches. The first that does not
    /// come stops it.
    pub(super) fn bring(&self, from: u64, to: u64, cause: Cause) -> ZxResult {
        self.bring_with(from, to, cause, &mut || Ok(()))
    }

    /// [`Blocks::bring`], and `then` before any of them can leave.
    fn bring_with(
        &self,
        from: u64,
        to: u64,
        cause: Cause,
        then: &mut dyn FnMut() -> ZxResult,
    ) -> ZxResult {
        if rm_is_copying_here() {
            // The RM is waiting for this very copy, and a move is a call to
            // it; and whoever holds the state may be waiting for the RM.
            return if self.any_away() {
                Err(ZxError::BAD_STATE)
            } else {
                then()
            };
        }
        let mut state = self.lock();
        let blocks: Vec<(u64, u32)> = state
            .away
            .range(from / BLOCK..to.div_ceil(BLOCK))
            .map(|(&n, &h_video)| (n, h_video))
            .collect();
        if let (Some(gpu), false) = (state.gpu.clone(), blocks.is_empty()) {
            // With its client gone the video memory is too.
            let (_open, by) = gpu.ctl.caller(gpu.who).ok_or(ZxError::IO)?;
            for (n, h_video) in blocks {
                let began = now();
                let (moved, status) = self
                    .rm
                    .move_block(&by, &backwards(self.to_video(&gpu, n, h_video)));
                if status != NV_OK {
                    let (start, length) = self.block(n);
                    move_failed("to system memory", start, length, moved, status);
                    state.settled = true;
                }
                if matches!(moved, nvctl::Moved::Not | nvctl::Moved::Busy) {
                    return Err(ZxError::IO);
                }
                // Lost or not, the copy was over: the system pages have it.
                self.rm.free(&by, gpu.h_client, h_video);
                state.away.remove(&n);
                self.away.fetch_sub(1, Ordering::SeqCst);
                self.tell(gpu.gpu, false, cause, self.block(n), began);
            }
        }
        then()
    }

    /// The whole range back.
    pub(super) fn bring_all(&self) -> ZxResult {
        if !self.any_away() {
            return Ok(());
        }
        self.bring(self.base, self.end, Cause::Coherence)
    }

    /// Give back the video memory of the blocks away with what is in it: the
    /// range is going, or its mapping on the GPU went.
    pub(super) fn forget(&self) {
        let mut state = self.lock();
        let away = core::mem::take(&mut state.away);
        self.away.fetch_sub(away.len(), Ordering::SeqCst);
        let Some(gpu) = state.gpu.take() else {
            return;
        };
        if let Some((_open, by)) = gpu.ctl.caller(gpu.who) {
            for h_video in away.into_values() {
                self.rm.free(&by, gpu.h_client, h_video);
            }
        }
    }

    /// Block `n` from its system pages to `h_video`.
    fn to_video(&self, gpu: &OnGpu, n: u64, h_video: u32) -> nvctl::BlockMove {
        let (start, length) = self.block(n);
        nvctl::BlockMove {
            h_client: gpu.h_client,
            h_device: gpu.h_device,
            h_va_space: gpu.h_va_space,
            h_virtual: gpu.map.h_virtual,
            virtual_base: self.base,
            base: start,
            length,
            h_from: gpu.map.h_memory,
            from_offset: start - self.base,
            h_to: h_video,
            to_offset: 0,
        }
    }

    #[cfg(test)]
    pub(super) fn away_blocks(&self) -> Vec<u64> {
        let state = self.lock();
        assert_eq!(self.away.load(Ordering::SeqCst), state.away.len());
        state.away.keys().map(|&n| self.block(n).0).collect()
    }
}

/// `m` the other way.
fn backwards(m: nvctl::BlockMove) -> nvctl::BlockMove {
    nvctl::BlockMove {
        h_from: m.h_to,
        from_offset: m.to_offset,
        h_to: m.h_from,
        to_offset: m.from_offset,
        ..m
    }
}

impl Keeper for Blocks {
    fn any_away(&self) -> bool {
        self.away.load(Ordering::SeqCst) != 0
    }

    fn at_home(&self, first: usize, end: usize, then: &mut dyn FnMut() -> ZxResult) -> ZxResult {
        let at = |page: usize| {
            self.base
                .saturating_add((page as u64).saturating_mul(PAGE_4K))
        };
        self.bring_with(at(first), at(end), Cause::Coherence, then)
    }

    fn touched(&self, page: usize, write: bool) {
        // As in `bring_with`: whoever holds the state may wait for the RM.
        if !self.listeners.any() || rm_is_copying_here() {
            return;
        }
        let address = self.base + page as u64 * PAGE_4K;
        if self.lock().away.contains_key(&(address / BLOCK)) {
            let preferred = self.policy.lock().1;
            self.listeners.cpu_faulted(address, write, preferred);
        }
    }

    fn pinned(&self) {
        self.pins.fetch_add(1, Ordering::SeqCst);
    }

    fn unpinned(&self) {
        self.pins.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The CPUs copying to or from a program's memory for the RM right now, one
/// bit each.
static RM_COPIES: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// This CPU's bit of [`RM_COPIES`].
fn copies_here() -> (&'static AtomicU64, u64) {
    let cpu = kernel_hal::cpu::cpu_id() as usize;
    (&RM_COPIES[cpu / 64 % RM_COPIES.len()], 1 << (cpu % 64))
}

fn rm_is_copying_here() -> bool {
    let (cpus, bit) = copies_here();
    cpus.load(Ordering::SeqCst) & bit != 0
}

/// While it lives, this CPU is copying to or from a program's memory for the
/// RM, which waits for it: a block of managed memory that is away cannot be
/// brought back by asking the RM, and the copy is refused instead.
pub struct RmCopy(());

impl RmCopy {
    pub fn begin() -> RmCopy {
        let (cpus, bit) = copies_here();
        cpus.fetch_or(bit, Ordering::SeqCst);
        RmCopy(())
    }
}

impl Drop for RmCopy {
    fn drop(&mut self) {
        let (cpus, bit) = copies_here();
        cpus.fetch_and(!bit, Ordering::SeqCst);
    }
}

static FIRST_AWAY: AtomicBool = AtomicBool::new(false);
static NO_VIDEO_MEMORY: AtomicBool = AtomicBool::new(false);

/// The first block a GPU had no memory for, in the log.
fn no_video_memory(start: u64, length: u64, status: u32) {
    if !NO_VIDEO_MEMORY.swap(true, Ordering::Relaxed) {
        zcore_drivers::klog_warn!(
            "[nvidia-uvm] UVM_MIGRATE: no video memory for {:#x}..{:#x} (RM status {:#x}); it stays in system memory, and only this first one is said",
            start,
            start + length,
            status
        );
    }
}

/// A move the RM did not do, or not wholly. The range moves no more blocks
/// to video memory after one, so there is little to say.
fn move_failed(where_to: &str, start: u64, length: u64, moved: nvctl::Moved, status: u32) {
    zcore_drivers::klog_warn!(
        "[nvidia-uvm] managed memory {:#x}..{:#x} {}: RM status {:#x}, {:?}",
        start,
        start + length,
        where_to,
        status,
        moved
    );
}
