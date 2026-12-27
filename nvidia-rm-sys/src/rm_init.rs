//! Safe Rust entry points for `vendor/eclipse_rm_init.c` -- Eclipse's own
//! equivalent of what NVIDIA's real Linux platform layer does in
//! arch/nvalloc/unix/src/osinit.c (osRmInitRm / osInitNvMapping /
//! RmInitAdapter) to bring up the real, portable RM core: construct the
//! OBJSYS singleton and resource server, then attach a GPU by real PCI
//! location and BAR info. See that file's own header comment for the
//! full real-vs-ours breakdown and the one known gap (REGISTER_ALL_HALS).
use crate::types::*;

#[cfg(test)]
extern crate std;

// ---------------------------------------------------------------------
// RM call gate: serialize EVERY entry into the RM from ioctl-time paths.
//
// Why: the RM's own API lock (`rmapiLockAcquire`) is real, but its
// CONTENDED path -- priority queues, condition waits, os-layer sleep
// primitives -- has never executed in this port. It could not: while
// `os_get_current_thread` returned 0 for every thread, contention was
// refused up front (`NV_ERR_INVALID_LOCK_STATE`) instead of blocking, so
// the wait machinery was dead code. The moment real thread ids landed,
// the first concurrent ioctl pair (a compositor submitting on one thread
// while allocating its swapchain on another) drove the RM into that
// untested blocking path on real hardware and the machine froze at boot
// with a dead console.
//
// This gate keeps the RM effectively single-threaded, which is the state
// every line of RM code in this port has ever been validated in: one
// caller inside the RM at a time, everyone else spins HERE -- in OUR
// code, preemptible, with IRQs on -- rather than in the RM's wait path.
// `rmapiLockAcquire` then always finds the lock free and its blocking
// path stays unexercised.
//
// EVERY entry means every entry, bring-up included. The gate used to sit
// only on the ioctl-time calls, and that was enough while the only RM work
// outside them ran before userspace existed. It stopped being enough the
// day the console GPU's bring-up moved into a deferred task: from the
// desktop's point of view the card comes up in the MIDDLE of the session,
// and for the ~8 s that takes, a compositor ioctl and the bring-up are two
// threads inside the RM at once. With `os_get_current_thread` reporting the
// same constant id for both -- which is deliberate, see
// `set_rm_thread_id_provider`'s caller -- the RM reads the second caller as
// the owner of the first one's locks and answers
// `NV_ERR_INVALID_LOCK_STATE` (0x2f) to everything: a real boot had every
// RM-backed ioctl between 11 s and 18 s fail that way, labwc gave up on its
// renderer after two tries and spent the whole session on pixman.
//
// But the bring-up itself must never WAIT for the gate, and that asymmetry
// is the design. Its early stages run inside a window the deferred task
// opens by PARKING THE SCANOUT on a clock, and a wait in there -- of any
// length, bounded or not -- pushes the ladder's SEC2 `STARTCPU` store out of
// the hole that makes it safe. Two earlier attempts at this same fix did
// exactly that, and both lost the monitor. So there are three kinds of entry
// point here, and `tests/rm_gate.rs` holds the exact membership of each:
//
//   * `RmGate::lock()` -- waits. Everything that arrives from an ioctl or
//     from a `/proc` read. The waiting IS the fix: it turns a 0x2f into a
//     slow success while a bring-up stage is in flight.
//   * `RmGate::try_lock()` -- never waits. The console bring-up chain, and
//     only it. It takes the gate when free, which is the normal case and is
//     what makes those ioctl callers wait at all; when it is not free it
//     runs exactly as it ran before this gate existed. No worse than before
//     is the floor here, not the goal.
//   * neither -- the per-frame reads (`hwflip_ready`, `hwflip_pending`,
//     `hwflip_iso_builds`, `gr_ready`) and the cursor move. None of them
//     allocates, and a 0x2f from one of those costs a frame, not a session.
//
// NOT `lock::Mutex`: that is an IRQ-disabling spinlock, and RM calls can
// legitimately take hundreds of milliseconds (`exec_submit_signaled`
// polls its fence for up to 500 ms) -- holding an IRQ-off lock that long
// stalls timers and input and trips the deadlock watchdog. A plain
// atomic + `spin_loop` burns at most one preemptible timeslice per
// waiting thread, which the scheduler already handles.
// ---------------------------------------------------------------------
static RM_CALL_GATE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Test-only: the one turnstile for anything that *asserts* about
/// [`RM_CALL_GATE`].
///
/// The gate is a process-global and `cargo test` runs test functions in
/// parallel, so a test reading "was the gate held during this call" would
/// otherwise see whatever another test was doing. Every test that looks at the
/// gate -- directly, or through the `gate_held` the CE double records -- holds
/// THIS lock. Tests that merely *take* the gate need nothing: that is what it
/// is for.
#[cfg(test)]
pub(crate) fn gate_test_turnstile() -> std::sync::MutexGuard<'static, ()> {
    static TURNSTILE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // A test that panicked while holding it poisoned it; the gate itself is put
    // back by `RmGate`'s own `Drop`, so the next test can still proceed.
    TURNSTILE.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) struct RmGate;

impl RmGate {
    pub(crate) fn lock() -> RmGate {
        use core::sync::atomic::Ordering;
        let mut spins = 0u32;
        while RM_CALL_GATE.swap(true, Ordering::Acquire) {
            spins = spins.wrapping_add(1);
            if spins & 511 == 0 {
                lock::pump();
            }
            core::hint::spin_loop();
        }
        RmGate
    }

    /// Takes the gate ONLY if it is free. `None` means somebody else is
    /// inside the RM right now and the caller must carry on WITHOUT it.
    ///
    /// This exists for one family of callers: the console GPU's bring-up
    /// ladder, which runs inside a window the deferred task opens by PARKING
    /// THE SCANOUT on a clock. Waiting in there -- for any length of time,
    /// bounded or not -- is how two earlier attempts at this very fix lost
    /// the monitor: the ladder reaches the SEC2 `STARTCPU` store outside the
    /// hole that makes it safe. So the ladder never waits. It takes the gate
    /// when it is free, which is the normal case and is what makes every
    /// client ioctl of the next eight seconds WAIT instead of collecting
    /// `NV_ERR_INVALID_LOCK_STATE`; and when it is not free it runs exactly
    /// as it ran before this gate existed. Never better than the old
    /// behaviour is the floor, not the goal.
    pub(crate) fn try_lock() -> Option<RmGate> {
        use core::sync::atomic::Ordering;
        if RM_CALL_GATE.swap(true, Ordering::Acquire) {
            None
        } else {
            Some(RmGate)
        }
    }
}

impl Drop for RmGate {
    fn drop(&mut self) {
        RM_CALL_GATE.store(false, core::sync::atomic::Ordering::Release);
    }
}

extern "C" {
    fn eclipse_rm_init_core() -> NV_STATUS;

    fn eclipse_rm_attach_gpu(
        domain: NvU32,
        bus: NvU8,
        device: NvU8,
        bar0_phys: NvU64,
        bar0_virt: *mut c_void,
        bar0_len: NvU64,
        bar1_phys: NvU64,
        bar1_len: NvU64,
        bar2_phys: NvU64,
        bar2_len: NvU64,
        out_device_instance: *mut NvU32,
    ) -> NV_STATUS;

    fn eclipse_rm_init_gsp(device_instance: NvU32, buf: *const c_void, size: NvU32) -> NV_STATUS;
}

/// Constructs the real OBJSYS singleton and the RM resource server.
/// Call exactly once, before the first `attach_gpu`.
pub fn init_core() -> NV_STATUS {
    let _gate = RmGate::try_lock();
    unsafe { eclipse_rm_init_core() }
}

/// Attaches a GPU to RM by its real PCI location and BAR0/BAR1/BAR2
/// physical/virtual addresses, mirroring what NVIDIA's own
/// `osInitNvMapping` packages into a `GPUATTACHARG`. `bar0_virt` must
/// already be mapped (Eclipse maps BAR0 during PCI probe); BAR1 (FB) and
/// BAR2 (IMEM) are passed as physical addresses only, same as the real
/// driver (`fbBaseAddr`/`instBaseAddr = NULL // not mapped`). BAR2 becomes
/// `GPUATTACHARG.instPhysAddr`/`instLength`, required by the BAR2 MMU
/// self-test in `gpuStateInit` (osinit.c:708).
///
/// Returns the real RM device instance on success.
#[allow(clippy::too_many_arguments)]
pub fn attach_gpu(
    domain: u32,
    bus: u8,
    device: u8,
    bar0_phys: u64,
    bar0_virt: *mut c_void,
    bar0_len: u64,
    bar1_phys: u64,
    bar1_len: u64,
    bar2_phys: u64,
    bar2_len: u64,
) -> Result<u32, NV_STATUS> {
    let _gate = RmGate::try_lock();
    let mut device_instance: NvU32 = 0;
    let status = unsafe {
        eclipse_rm_attach_gpu(
            domain,
            bus,
            device,
            bar0_phys,
            bar0_virt,
            bar0_len,
            bar1_phys,
            bar1_len,
            bar2_phys,
            bar2_len,
            &mut device_instance,
        )
    };
    if status == NV_OK {
        Ok(device_instance)
    } else {
        Err(status)
    }
}

/// Boots GSP-RM on an already-attached GPU via the real, vendored
/// `kgspInitRm`, given the raw bytes of NVIDIA's `gsp.bin` (the one
/// firmware blob genuinely external to the open-sourced RM core --
/// everything else `kgspInitRm` needs, it self-derives from `buf` or
/// from bindata already compiled into this crate). `device_instance` is
/// the value returned by a prior successful `attach_gpu`.
pub fn init_gsp(device_instance: u32, buf: &[u8]) -> Result<(), NV_STATUS> {
    let _gate = RmGate::try_lock();
    let status = unsafe {
        eclipse_rm_init_gsp(
            device_instance,
            buf.as_ptr() as *const c_void,
            buf.len() as NvU32,
        )
    };
    if status == NV_OK {
        Ok(())
    } else {
        Err(status)
    }
}

/// Fixed-layout mirror of `EclipseGspInfo` (vendor/eclipse_rm_init.c): the
/// subset of `GspStaticConfigInfo` that the live GSP-RM returned during
/// `kgspInitRm`'s GET_GSP_STATIC_INFO RPC. All-zero fields mean the RPC has
/// not run yet (gpustep6 not completed on this GPU).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GspInfo {
    pub gpu_name: [u8; 64],
    pub gpu_short_name: [u8; 64],
    pub fb_length: NvU64,
    pub fb_bus_width: NvU32,
    pub fb_ram_type: NvU32,
    pub l2_cache_size: NvU32,
    pub vbios_valid: u8,
    pub vbios_sub_vendor: NvU32,
    pub vbios_sub_device: NvU32,
}

extern "C" {
    fn eclipse_rm_get_gsp_info(device_instance: NvU32, info: *mut GspInfo) -> NV_STATUS;
}

/// Reads back the firmware-provided static config for an attached GPU.
pub fn get_gsp_info(device_instance: u32) -> Result<GspInfo, NV_STATUS> {
    let _gate = RmGate::try_lock();
    let mut info = GspInfo {
        gpu_name: [0; 64],
        gpu_short_name: [0; 64],
        fb_length: 0,
        fb_bus_width: 0,
        fb_ram_type: 0,
        l2_cache_size: 0,
        vbios_valid: 0,
        vbios_sub_vendor: 0,
        vbios_sub_device: 0,
    };
    let status = unsafe { eclipse_rm_get_gsp_info(device_instance, &mut info) };
    if status == NV_OK {
        Ok(info)
    } else {
        Err(status)
    }
}

/// Fixed-layout mirror of `EclipseRmApiDemo` (vendor/eclipse_rm_init.c):
/// results of three read-only RM API controls executed by the live GSP-RM's
/// own resource server via `rpcRmApiControl_GSP` (the GSP_RM_CONTROL RPC).
/// Each control carries its own NV_STATUS so partial success is visible.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct RmApiDemo {
    pub name_status: NV_STATUS,
    pub name: [u8; 64],
    pub gid_status: NV_STATUS,
    pub gid_length: NvU32,
    pub gid: [u8; 136],
    pub fb_status: NV_STATUS,
    pub heap_size_kb: NvU32,
    pub heap_free_kb: NvU32,
    pub bus_width: NvU32,
}

extern "C" {
    fn eclipse_rm_step8(device_instance: NvU32, out: *mut RmApiDemo) -> NV_STATUS;
}

/// Runs the step-8 RM-API-control demo against the live GSP.
pub fn rm_api_demo(device_instance: u32) -> Result<RmApiDemo, NV_STATUS> {
    let _gate = RmGate::try_lock();
    let mut out = RmApiDemo {
        name_status: 0,
        name: [0; 64],
        gid_status: 0,
        gid_length: 0,
        gid: [0; 136],
        fb_status: 0,
        heap_size_kb: 0,
        heap_free_kb: 0,
        bus_width: 0,
    };
    let status = unsafe { eclipse_rm_step8(device_instance, &mut out) };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

/// Fixed-layout mirror of `EclipseGrProbe` (vendor/eclipse_rm_init.c): the
/// graphics/compute (GR) engine's shader config as reported by the live GSP-RM
/// via the GR_GET_GPC_MASK / GR_GET_TPC_MASK controls. Turing packs TWO SMs
/// per TPC (Volta+ layout), so the usable SM count is `2 * total_tpc`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GrProbe {
    pub gpc_mask_status: NV_STATUS,
    pub gpc_mask: NvU32,
    pub num_gpc: NvU32,
    pub tpc_mask_status: NV_STATUS,
    pub total_tpc: NvU32,
    pub per_gpc_tpc: [NvU32; 8],
}

extern "C" {
    fn eclipse_rm_step15(device_instance: NvU32, out: *mut GrProbe) -> NV_STATUS;
}

/// Probes the GR (graphics/compute) engine's GPC/TPC/SM config on a
/// state-loaded GPU, over the live GSP resource server.
pub fn step15(device_instance: u32) -> Result<GrProbe, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut out = GrProbe {
        gpc_mask_status: 0,
        gpc_mask: 0,
        num_gpc: 0,
        tpc_mask_status: 0,
        total_tpc: 0,
        per_gpc_tpc: [0; 8],
    };
    let status = unsafe { eclipse_rm_step15(device_instance, &mut out) };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

/// One row of the GSP-reported interrupt kernel table (mirror of
/// `EclipseIntrTableEntry`): which engine (MC_ENGINE_IDX_*) owns which
/// stall/nonstall vector in the Turing+ CPU_INTR tree, plus its legacy PMC
/// mask. `0xFFFFFFFF` vectors mean not-applicable.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct IntrTableEntry {
    pub engine_idx: NvU32,
    pub pmc_intr_mask: NvU32,
    pub vector_stall: NvU32,
    pub vector_non_stall: NvU32,
}

/// Mirror of `EclipseIntrTable`: the live GSP-RM's authoritative
/// vector->engine interrupt map (NV2080_CTRL_CMD_INTERNAL_INTR_GET_KERNEL_TABLE,
/// the same control kernel RM uses to build its own interrupt table).
#[repr(C)]
pub struct IntrTable {
    pub ctrl_status: NV_STATUS,
    pub table_len: NvU32,
    pub entries: [IntrTableEntry; 128],
}

extern "C" {
    fn eclipse_rm_intr_table(device_instance: NvU32, out: *mut IntrTable) -> NV_STATUS;
}

/// Mirror of `EclipseGrAlloc` (vendor/eclipse_rm_init.c): per-stage NV_STATUS
/// (`0xFFFFFFFF` = not reached) and the allocated handles of the GR
/// allocation ladder: client -> device -> subdevice -> VA space -> TSG
/// (GRAPHICS engine) -> context share. Handles stay alive C-side for step17.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GrAlloc {
    pub client_status: NvU32,
    pub device_status: NvU32,
    pub subdev_status: NvU32,
    pub vas_status: NvU32,
    pub tsg_status: NvU32,
    pub ctxshare_status: NvU32,
    pub h_client: NvU32,
    pub h_device: NvU32,
    pub h_subdevice: NvU32,
    pub h_vas: NvU32,
    pub h_tsg: NvU32,
    pub h_ctxshare: NvU32,
}

/// How many GPUs the C glue keeps a GR ladder for: `ECLIPSE_MAX_GPUS` in
/// `vendor/eclipse_rm_init.c`, where every per-GPU cache (the step-16 ladder,
/// the step-17 channel, the per-client contexts and their peer fences) is a
/// fixed array indexed by RM device instance.
///
/// It is checked ONCE, where an instance first enters this port -- the
/// `attach_gpu` that produced it -- rather than in each of the thirty-odd C
/// entry points that index by it. A card whose instance has no slot is a card
/// this port will not serve; sharing a slot is precisely the bug the per-GPU
/// arrays exist to end.
pub const MAX_LADDER_GPUS: u32 = 8;

extern "C" {
    fn eclipse_rm_step16(device_instance: NvU32, out: *mut GrAlloc) -> NV_STATUS;
    fn eclipse_rm_gr_ready(device_instance: NvU32) -> NvBool;
}

/// Whether the step-16 ladder has been built on `device_instance`: the client,
/// device and VA space that context 0 IS and that every client context
/// (`ctx_alloc`) on that card is made out of.
///
/// This is what VA-space work needs, and it is STICKY: it stays true once the
/// ladder is up, whoever ran it and whether or not anyone still holds a
/// channel. Asking "is some RM-backed channel live right now?" instead is the
/// bug this replaces -- NVK creates a throwaway channel during enumeration and
/// frees it before `vkCreateDevice` binds anything, so the answer was "no" at
/// exactly the moment the first real bind arrived.
///
/// Per CARD, like the ladder itself: each GPU builds its own, so asking for
/// the machine would tell a card with no ladder that it has one the moment
/// another card built theirs. An instance with no slot
/// (see [`MAX_LADDER_GPUS`]) answers `false`.
///
/// Reads one C array entry: no RM call, no lock, no `RmGate`.
pub fn gr_ready(device_instance: NvU32) -> bool {
    unsafe { eclipse_rm_gr_ready(device_instance) != 0 }
}

/// Runs the step-16 GR allocation ladder on a state-loaded GPU (idempotent:
/// repeat calls return the cached, still-alive allocation).
pub fn step16(device_instance: u32) -> Result<GrAlloc, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut out = GrAlloc {
        client_status: 0xFFFF_FFFF,
        device_status: 0xFFFF_FFFF,
        subdev_status: 0xFFFF_FFFF,
        vas_status: 0xFFFF_FFFF,
        tsg_status: 0xFFFF_FFFF,
        ctxshare_status: 0xFFFF_FFFF,
        h_client: 0,
        h_device: 0,
        h_subdevice: 0,
        h_vas: 0,
        h_tsg: 0,
        h_ctxshare: 0,
    };
    let status = unsafe { eclipse_rm_step16(device_instance, &mut out) };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

/// Mirror of `EclipseGrChannel` (vendor/eclipse_rm_init.c): per-stage
/// NV_STATUS (`0xFFFFFFFF` = not reached) and handles for the step-17
/// compute-channel bring-up on the step-16 ladder.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GrChannel {
    pub userd_status: NvU32,
    pub buf_status: NvU32,
    pub virt_status: NvU32,
    pub map_status: NvU32,
    pub notif_status: NvU32,
    pub chan_status: NvU32,
    pub compute_status: NvU32,
    pub sched_status: NvU32,
    pub h_userd: NvU32,
    pub h_phys_buf: NvU32,
    pub h_virt_buf: NvU32,
    pub h_notifier: NvU32,
    pub h_channel: NvU32,
    pub h_compute: NvU32,
    pub channel_class: NvU32,
    pub userd_size: NvU32,
    pub buf_gpu_va: u64,
}

extern "C" {
    fn eclipse_rm_step17(device_instance: NvU32, out: *mut GrChannel) -> NV_STATUS;
}

/// Runs step-17 (USERD + buffers + GPFIFO channel + TURING_COMPUTE_A +
/// schedule) on the cached step-16 ladder. Idempotent.
pub fn step17(device_instance: u32) -> Result<GrChannel, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut out = GrChannel {
        userd_status: 0xFFFF_FFFF,
        buf_status: 0xFFFF_FFFF,
        virt_status: 0xFFFF_FFFF,
        map_status: 0xFFFF_FFFF,
        notif_status: 0xFFFF_FFFF,
        chan_status: 0xFFFF_FFFF,
        compute_status: 0xFFFF_FFFF,
        sched_status: 0xFFFF_FFFF,
        h_userd: 0,
        h_phys_buf: 0,
        h_virt_buf: 0,
        h_notifier: 0,
        h_channel: 0,
        h_compute: 0,
        channel_class: 0,
        userd_size: 0,
        buf_gpu_va: 0,
    };
    let status = unsafe { eclipse_rm_step17(device_instance, &mut out) };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

/// Mirror of `EclipseCtxAlloc` (vendor/eclipse_rm_init.c): a full INDEPENDENT
/// per-process GR context -- its own VAS + TSG + context share + USERD +
/// channel buffer + GPFIFO channel + TURING_COMPUTE_A -- built on the shared
/// client/device/subdevice the compositor's step16 already created. Per-stage
/// NV_STATUS (`0xFFFFFFFF` = not reached) plus the handles and the channel
/// buffer's GPU VA. Field order/types MUST match the C struct byte-for-byte.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CtxAlloc {
    pub vas_status: NvU32,
    pub tsg_status: NvU32,
    pub ctxshare_status: NvU32,
    pub userd_status: NvU32,
    pub buf_status: NvU32,
    pub virt_status: NvU32,
    pub map_status: NvU32,
    pub notif_status: NvU32,
    pub chan_status: NvU32,
    pub compute_status: NvU32,
    pub sched_status: NvU32,
    pub h_vas: NvU32,
    pub h_tsg: NvU32,
    pub h_ctxshare: NvU32,
    pub h_userd: NvU32,
    pub h_phys_buf: NvU32,
    pub h_virt_buf: NvU32,
    pub h_notifier: NvU32,
    pub h_channel: NvU32,
    pub h_compute: NvU32,
    pub channel_class: NvU32,
    pub userd_size: NvU32,
    pub buf_gpu_va: u64,
}

extern "C" {
    fn eclipse_rm_ctx_alloc(gpuInstance: NvU32, ctxIdx: NvU32, out: *mut CtxAlloc) -> NV_STATUS;
}

/// Allocate an independent per-process GR context on the shared step-16 ladder.
/// `ctx_idx` is in `1..8` (index 0 is the compositor's singleton, served by
/// step16/step17 and never routed here). See the C for why a second client
/// cannot share the compositor's single channel/VA space. Idempotent per index.
/// `pid` is the process this context is being built for: the RM client it
/// hangs off is filed under it, and that is what puts the process in
/// `nvidia-smi`'s table. Serialized through `RmGate` like every other RM
/// entry.
pub fn ctx_alloc(device_instance: u32, ctx_idx: u32, pid: u32) -> Result<CtxAlloc, NV_STATUS> {
    let _gate = RmGate::lock();
    // The RM client this context is built under is filed under `pid`
    // (`RmClient::ProcID`), which is the whole of what
    // `NV2080_CTRL_CMD_GPU_GET_PIDS` answers with. Entered inside the gate,
    // which this already holds, and dropped with it.
    let _who = crate::frontend::AttributedTo::enter(pid);
    let mut out = CtxAlloc {
        vas_status: 0xFFFF_FFFF,
        tsg_status: 0xFFFF_FFFF,
        ctxshare_status: 0xFFFF_FFFF,
        userd_status: 0xFFFF_FFFF,
        buf_status: 0xFFFF_FFFF,
        virt_status: 0xFFFF_FFFF,
        map_status: 0xFFFF_FFFF,
        notif_status: 0xFFFF_FFFF,
        chan_status: 0xFFFF_FFFF,
        compute_status: 0xFFFF_FFFF,
        sched_status: 0xFFFF_FFFF,
        h_vas: 0,
        h_tsg: 0,
        h_ctxshare: 0,
        h_userd: 0,
        h_phys_buf: 0,
        h_virt_buf: 0,
        h_notifier: 0,
        h_channel: 0,
        h_compute: 0,
        channel_class: 0,
        userd_size: 0,
        buf_gpu_va: 0,
    };
    let status = unsafe { eclipse_rm_ctx_alloc(device_instance, ctx_idx, &mut out) };
    crate::ctx_history::record(
        device_instance,
        ctx_idx,
        format_args!(
            "ctx_alloc pid={} -> {:#x} (channel h={:#x} compute h={:#x})",
            pid, status, out.h_channel, out.h_compute
        ),
    );
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

extern "C" {
    fn eclipse_rm_ctx_free(gpuInstance: NvU32, ctxIdx: NvU32) -> NV_STATUS;
    fn eclipse_rm_ctx0_reset(gpuInstance: NvU32) -> NV_STATUS;
}

/// Free a per-process GR context built by [`ctx_alloc`] (channel + compute +
/// USERD + notifier + virtual/physical buffer + context share + TSG + VA
/// space) and clear its cache slot, so the index can be rebuilt fresh. Called
/// on process exit. `ctx_idx` in `1..8` (index 0 is the compositor's singleton
/// and is never freed here). A no-op if the index was never allocated.
/// Serialized through `RmGate` like every other RM entry.
pub fn ctx_free(device_instance: u32, ctx_idx: u32) -> NV_STATUS {
    let _gate = RmGate::lock();
    let status = unsafe { eclipse_rm_ctx_free(device_instance, ctx_idx) };
    crate::ctx_history::record(
        device_instance,
        ctx_idx,
        format_args!("ctx_free -> {:#x}", status),
    );
    status
}

/// Tear down context 0's singleton step17 channel and clear its cache so the
/// next [`step17`] call rebuilds a fresh compositor channel. Keeps step16's
/// shared ladder alive. Serialized through [`RmGate`] like every RM entry.
pub fn ctx0_reset(device_instance: u32) -> NV_STATUS {
    let _gate = RmGate::lock();
    unsafe { eclipse_rm_ctx0_reset(device_instance) }
}

extern "C" {
    fn eclipse_rm_ctx_prime(gpuInstance: NvU32, ctxIdx: NvU32) -> NV_STATUS;
}

/// Prime a per-process GR context's golden context by running step-18's minimal
/// compute stream (host-sem RELEASE + `SET_OBJECT(TURING_COMPUTE_A)` + engine
/// report-sem RELEASE) on the context's own channel and CPU-polling the engine
/// semaphore. The compute engine loads a channel's golden context on its first
/// submission; for the compositor (ctx 0) step-18 does this at bring-up, but a
/// client context (ctx `1..8`) would otherwise hit that cold load on NVK's very
/// first push — which hangs the PBDMA before it reaches NVK's fence
/// (observed on RTX as `GPGet=1 GPPut=2`, no MMU fault, no GR exception).
/// Priming it here loads the golden context up front so NVK's first real
/// submission runs warm.
///
/// Returns `NV_OK` if the engine semaphore lands (golden context loaded), or
/// `NV_ERR_TIMEOUT` if the engine does not respond within the internal bound
/// (~500 ms). The caller keeps the context regardless: a prime timeout is
/// diagnostic, not fatal — worst case the client sees the same cold-load hang
/// it would have without priming. `ctx_idx` in `1..8`. Serialized through
/// `RmGate` like every other RM entry.
pub fn ctx_prime(device_instance: u32, ctx_idx: u32) -> NV_STATUS {
    let _gate = RmGate::lock();
    let status = unsafe { eclipse_rm_ctx_prime(device_instance, ctx_idx) };
    crate::ctx_history::record(
        device_instance,
        ctx_idx,
        format_args!("ctx_prime -> {:#x}", status),
    );
    status
}

/// Mirror of `EclipseHwCursorInit` (vendor/eclipse_rm_init.c): per-stage
/// NV_STATUS (`0xFFFFFFFF` = not reached) for the hardware-cursor bring-up
/// ladder -- NVC570 display parent, core pushbuffer + ctxdma, error notifier,
/// NVC57D core channel, cursor vidmem surface + ctxdma, NVC57A cursor PIO.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct HwCursorInit {
    pub disp_status: NvU32,
    pub pb_mem_status: NvU32,
    pub pb_dma_status: NvU32,
    pub not_mem_status: NvU32,
    pub not_dma_status: NvU32,
    pub core_status: NvU32,
    pub core_map_status: NvU32,
    pub curs_mem_status: NvU32,
    pub curs_dma_status: NvU32,
    pub curs_chan_status: NvU32,
    pub num_heads: NvU32,
}

extern "C" {
    fn eclipse_rm_hwcursor_init(
        gpuInstance: NvU32,
        head: NvU32,
        out: *mut HwCursorInit,
    ) -> NV_STATUS;
    fn eclipse_rm_hwcursor_image(
        gpuInstance: NvU32,
        argb: *const u32,
        w: NvU32,
        h: NvU32,
    ) -> NV_STATUS;
    fn eclipse_rm_hwcursor_move(gpuInstance: NvU32, x: i32, y: i32) -> NV_STATUS;
    fn eclipse_rm_hwcursor_hide(gpuInstance: NvU32) -> NV_STATUS;
}

/// Bring up the REAL display-engine cursor plane (NVC570 + NVC57D core +
/// NVC57A cursor-immediate) on `head`. Opt-in and experimental: the head was
/// lit by the UEFI GOP, not by this driver, so treat any failure as expected
/// bring-up territory -- the per-stage statuses in the returned struct say
/// exactly how far it got, and the caller keeps the software cursor on any
/// failure. Idempotent once ready. Serialized through `RmGate`.
pub fn hwcursor_init(device_instance: u32, head: u32) -> (NV_STATUS, HwCursorInit) {
    let _gate = RmGate::lock();
    let mut out = HwCursorInit {
        disp_status: 0xFFFF_FFFF,
        pb_mem_status: 0xFFFF_FFFF,
        pb_dma_status: 0xFFFF_FFFF,
        not_mem_status: 0xFFFF_FFFF,
        not_dma_status: 0xFFFF_FFFF,
        core_status: 0xFFFF_FFFF,
        core_map_status: 0xFFFF_FFFF,
        curs_mem_status: 0xFFFF_FFFF,
        curs_dma_status: 0xFFFF_FFFF,
        curs_chan_status: 0xFFFF_FFFF,
        num_heads: 0,
    };
    let status = unsafe { eclipse_rm_hwcursor_init(device_instance, head, &mut out) };
    (status, out)
}

/// Upload a premultiplied-ARGB cursor image (`w`x`h`, both <= 64) into the
/// hardware cursor surface and enable the plane. `argb` must hold `w*h`
/// pixels. Serialized through `RmGate`.
pub fn hwcursor_image(device_instance: u32, argb: &[u32], w: u32, h: u32) -> NV_STATUS {
    if (w as usize) * (h as usize) > argb.len() {
        return 0x4; // NV_ERR_INVALID_ARGUMENT
    }
    let _gate = RmGate::lock();
    unsafe { eclipse_rm_hwcursor_image(device_instance, argb.as_ptr(), w, h) }
}

/// Move the hardware cursor. Pure PIO into the NVC57A control region -- no RM
/// entry, so deliberately NOT gated: this is the per-motion hot path and must
/// never contend with submits.
pub fn hwcursor_move(device_instance: u32, x: i32, y: i32) -> NV_STATUS {
    unsafe { eclipse_rm_hwcursor_move(device_instance, x, y) }
}

/// Disable the hardware cursor plane (userspace hid the cursor). Serialized
/// through `RmGate`.
pub fn hwcursor_hide(device_instance: u32) -> NV_STATUS {
    let _gate = RmGate::lock();
    unsafe { eclipse_rm_hwcursor_hide(device_instance) }
}

/// Per-stage NV_STATUS for NVC57E window ISO surface-flip bring-up.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct HwFlipInit {
    pub core_ensure_status: NvU32,
    pub win_pb_mem_status: NvU32,
    pub win_pb_dma_status: NvU32,
    pub win_chan_status: NvU32,
    pub win_map_status: NvU32,
    pub owner_status: NvU32,
    pub window_idx: NvU32,
}

extern "C" {
    fn eclipse_rm_hwflip_init(gpuInstance: NvU32, head: NvU32, out: *mut HwFlipInit) -> NV_STATUS;
    fn eclipse_rm_hwflip_surface(
        gpuInstance: NvU32,
        hMemory: NvU32,
        fbmemOffset: NvU64,
        width: NvU32,
        height: NvU32,
        pitchBytes: NvU32,
    ) -> NV_STATUS;
    fn eclipse_rm_hwflip_ready(gpuInstance: NvU32) -> NvBool;
    fn eclipse_rm_hwflip_pending(gpuInstance: NvU32) -> NvBool;
    fn eclipse_rm_hwflip_iso_builds(gpuInstance: NvU32) -> NvU64;
}

/// Bring up NVC57E window ISO flip (reuses/creates NVC570+NVC57D via hwcursor).
/// Opt-in `nvidia.surfaceflip`. Serialized through `RmGate`.
pub fn hwflip_init(device_instance: u32, head: u32) -> (NV_STATUS, HwFlipInit) {
    let _gate = RmGate::lock();
    let mut out = HwFlipInit {
        core_ensure_status: 0xFFFF_FFFF,
        win_pb_mem_status: 0xFFFF_FFFF,
        win_pb_dma_status: 0xFFFF_FFFF,
        win_chan_status: 0xFFFF_FFFF,
        win_map_status: 0xFFFF_FFFF,
        owner_status: 0xFFFF_FFFF,
        window_idx: 0,
    };
    let status = unsafe { eclipse_rm_hwflip_init(device_instance, head, &mut out) };
    (status, out)
}

/// Flip the window ISO surface to GEM VRAM `h_memory`.
/// `fbmem_offset` is the **plane offset within the BO/ctxdma** in bytes
/// (typically 0), in 256-byte units at the HW — not an absolute AT_GPU address.
///
/// Returns once the methods are kicked; it does not wait for the front end
/// to fetch them or for the panel to latch the flip (nouveau does not
/// either). `NV_ERR_BUSY_RETRY` means the previous flip is still being
/// fetched and nothing was written: drain with [`hwflip_pending`] first.
pub fn hwflip_surface(
    device_instance: u32,
    h_memory: u32,
    fbmem_offset: u64,
    width: u32,
    height: u32,
    pitch_bytes: u32,
) -> NV_STATUS {
    let _gate = RmGate::lock();
    unsafe {
        eclipse_rm_hwflip_surface(
            device_instance,
            h_memory,
            fbmem_offset,
            width,
            height,
            pitch_bytes,
        )
    }
}

/// Whether the NVC57E surface-flip ladder of GPU `device_instance` is ready.
/// Each GPU has its own ladder (core channel, window, cursor), as each has its
/// own `NVDevEvoRec` in nvkms.
pub fn hwflip_ready(device_instance: u32) -> bool {
    unsafe { eclipse_rm_hwflip_ready(device_instance) != 0 }
}

/// How many ISO context DMAs the flip path has allocated since boot.
///
/// The healthy number is one per distinct framebuffer the compositor ever
/// flips -- two or three for a wlroots swapchain, and then flat forever. A
/// count that tracks the flip count means the ctxdma table is thrashing and
/// every frame is paying an RM object free plus an RM object alloc inside the
/// RM API lock. Reads one C global: no RM call, no lock, no `RmGate`.
pub fn hwflip_iso_builds(device_instance: u32) -> u64 {
    unsafe { eclipse_rm_hwflip_iso_builds(device_instance) }
}

/// Whether the display front end is still fetching the last flip's methods
/// (window or core `Get` behind `Put`). `hwflip_surface` refuses with
/// `NV_ERR_BUSY_RETRY` while this holds, so a caller polls it first.
///
/// Deliberately NOT serialized through `RmGate`: it reads two mapped control
/// words and no RM state, and the whole point of polling it is to wait for
/// the panel OUTSIDE the gate, where the wait used to live (inside
/// `eclipse_rm_hwflip_surface`, 1 ms at a time, with the RM API and GPU
/// locks held). Not ready = nothing pending.
pub fn hwflip_pending(device_instance: u32) -> bool {
    unsafe { eclipse_rm_hwflip_pending(device_instance) != 0 }
}

/// Mirror of `EclipseGrLaunch` (vendor/eclipse_rm_init.c): per-stage
/// NV_STATUS (`0xFFFFFFFF` = not reached) for step-18, the first
/// Eclipse-authored pushbuffer submission (host + compute-engine
/// semaphore releases through the live step-17 channel).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GrLaunch {
    pub lookup_status: NvU32,
    pub map_status: NvU32,
    pub token_status: NvU32,
    pub submit_status: NvU32,
    pub host_sem_status: NvU32,
    pub eng_sem_status: NvU32,
    pub work_token: NvU32,
    pub runlist_id: NvU32,
    pub host_sem_value: NvU32,
    pub eng_sem_value: NvU32,
    pub host_poll_iters: NvU32,
    pub eng_poll_iters: NvU32,
    pub push_dwords: NvU32,
}

extern "C" {
    fn eclipse_rm_step18(device_instance: NvU32, out: *mut GrLaunch) -> NV_STATUS;
}

/// Runs step-18: writes semaphore-release methods into the step-17
/// pushbuffer, submits via GP entry + GPPut + usermode doorbell, and
/// CPU-polls both landing zones. Idempotent once fully successful.
pub fn step18(device_instance: u32) -> Result<GrLaunch, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut out = GrLaunch {
        lookup_status: 0xFFFF_FFFF,
        map_status: 0xFFFF_FFFF,
        token_status: 0xFFFF_FFFF,
        submit_status: 0xFFFF_FFFF,
        host_sem_status: 0xFFFF_FFFF,
        eng_sem_status: 0xFFFF_FFFF,
        work_token: 0,
        runlist_id: 0,
        host_sem_value: 0,
        eng_sem_value: 0,
        host_poll_iters: 0,
        eng_poll_iters: 0,
        push_dwords: 0,
    };
    let status = unsafe { eclipse_rm_step18(device_instance, &mut out) };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

/// Mirror of `EclipseGrCompute` (vendor/eclipse_rm_init.c): step-19, the
/// first real compute launch — a minimal SM75 kernel run via a QMD on the
/// live step-17/18 channel, verified by the QMD's RELEASE0 semaphore.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GrCompute {
    pub lookup_status: NvU32,
    pub map_status: NvU32,
    pub token_status: NvU32,
    pub submit_status: NvU32,
    pub fence_status: NvU32,
    pub sem_status: NvU32,
    pub work_token: NvU32,
    pub runlist_id: NvU32,
    pub fence_value: NvU32,
    pub fence_iters: NvU32,
    pub sem_value: NvU32,
    pub poll_iters: NvU32,
    pub push_dwords: NvU32,
    pub reserved_pad: NvU32,
    pub kernel_va: u64,
    pub qmd_va: u64,
}

extern "C" {
    fn eclipse_rm_step19(device_instance: NvU32, out: *mut GrCompute) -> NV_STATUS;
}

/// Runs step-19: builds a Turing (Volta V02_02) QMD pointing at a minimal
/// SM75 EXIT kernel, submits it via SEND_PCAS on the step-17/18 channel, and
/// CPU-polls the QMD RELEASE0 semaphore. Idempotent once the semaphore lands.
pub fn step19(device_instance: u32) -> Result<GrCompute, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut out = GrCompute {
        lookup_status: 0xFFFF_FFFF,
        map_status: 0xFFFF_FFFF,
        token_status: 0xFFFF_FFFF,
        submit_status: 0xFFFF_FFFF,
        fence_status: 0xFFFF_FFFF,
        sem_status: 0xFFFF_FFFF,
        work_token: 0,
        runlist_id: 0,
        fence_value: 0,
        fence_iters: 0,
        sem_value: 0,
        poll_iters: 0,
        push_dwords: 0,
        reserved_pad: 0,
        kernel_va: 0,
        qmd_va: 0,
    };
    let status = unsafe { eclipse_rm_step19(device_instance, &mut out) };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

/// Mirror of `EclipseGrStore` (vendor/eclipse_rm_init.c): step-20, a kernel
/// that stores a chosen value to a chosen VA from the SM (immediates patched
/// into the SASS), triple-verified: post-PCAS fence, QMD RELEASE0, and a CPU
/// readback of the destination dword.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GrStore {
    pub lookup_status: NvU32,
    pub map_status: NvU32,
    pub token_status: NvU32,
    pub submit_status: NvU32,
    pub fence_status: NvU32,
    pub sem_status: NvU32,
    pub store_status: NvU32,
    pub work_token: NvU32,
    pub runlist_id: NvU32,
    pub fence_value: NvU32,
    pub fence_iters: NvU32,
    pub sem_value: NvU32,
    pub sem_iters: NvU32,
    pub store_value: NvU32,
    pub push_dwords: NvU32,
    pub reserved_pad: NvU32,
    pub kernel_va: u64,
    pub qmd_va: u64,
    pub dest_va: u64,
}

extern "C" {
    fn eclipse_rm_step20(device_instance: NvU32, out: *mut GrStore) -> NV_STATUS;
}

/// Runs step-20: MOV/MOV/MOV/STG.E.SYS/EXIT kernel with runtime-patched
/// immediates on the proven step-19 QMD harness. Idempotent once the
/// RELEASE0 semaphore AND the stored value verify.
pub fn step20(device_instance: u32) -> Result<GrStore, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut out = GrStore {
        lookup_status: 0xFFFF_FFFF,
        map_status: 0xFFFF_FFFF,
        token_status: 0xFFFF_FFFF,
        submit_status: 0xFFFF_FFFF,
        fence_status: 0xFFFF_FFFF,
        sem_status: 0xFFFF_FFFF,
        store_status: 0xFFFF_FFFF,
        work_token: 0,
        runlist_id: 0,
        fence_value: 0,
        fence_iters: 0,
        sem_value: 0,
        sem_iters: 0,
        store_value: 0,
        push_dwords: 0,
        reserved_pad: 0,
        kernel_va: 0,
        qmd_va: 0,
        dest_va: 0,
    };
    let status = unsafe { eclipse_rm_step20(device_instance, &mut out) };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

/// Mirror of `EclipseGrThreads` (vendor/eclipse_rm_init.c): step-21, the
/// multi-thread kernel — 32 threads each compute out[tid] = tid*3+7 with
/// real scoreboarding (S2R + IMAD + IMAD.WIDE + STG), CPU-verified per slot.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GrThreads {
    pub lookup_status: NvU32,
    pub map_status: NvU32,
    pub token_status: NvU32,
    pub submit_status: NvU32,
    pub fence_status: NvU32,
    pub sem_status: NvU32,
    pub verify_status: NvU32,
    pub work_token: NvU32,
    pub runlist_id: NvU32,
    pub fence_iters: NvU32,
    pub sem_iters: NvU32,
    pub match_count: NvU32,
    pub first_bad_idx: NvU32,
    pub first_bad_val: NvU32,
    pub push_dwords: NvU32,
    pub reserved_pad: NvU32,
    pub kernel_va: u64,
    pub qmd_va: u64,
    pub out_va: u64,
    /// MMU-fault telemetry (filled by step23 only; 0xFFFF_FFFF ctrl status
    /// means "not queried"). Survives nv_printf capture truncation.
    pub fault_ctrl_status: NvU32,
    pub fault_addr_hi: NvU32,
    pub fault_addr_lo: NvU32,
    pub fault_type: NvU32,
}

extern "C" {
    fn eclipse_rm_step21(device_instance: NvU32, out: *mut GrThreads) -> NV_STATUS;
}

/// Runs step-21: 32-thread compute kernel with per-thread verification.
/// Idempotent once RELEASE0 lands and all 32 slots verify.
pub fn step21(device_instance: u32) -> Result<GrThreads, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut out = GrThreads {
        lookup_status: 0xFFFF_FFFF,
        map_status: 0xFFFF_FFFF,
        token_status: 0xFFFF_FFFF,
        submit_status: 0xFFFF_FFFF,
        fence_status: 0xFFFF_FFFF,
        sem_status: 0xFFFF_FFFF,
        verify_status: 0xFFFF_FFFF,
        work_token: 0,
        runlist_id: 0,
        fence_iters: 0,
        sem_iters: 0,
        match_count: 0,
        first_bad_idx: 0xFFFF_FFFF,
        first_bad_val: 0,
        push_dwords: 0,
        reserved_pad: 0,
        kernel_va: 0,
        qmd_va: 0,
        out_va: 0,
        fault_ctrl_status: 0xFFFF_FFFF,
        fault_addr_hi: 0,
        fault_addr_lo: 0,
        fault_type: 0,
    };
    let status = unsafe { eclipse_rm_step21(device_instance, &mut out) };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

extern "C" {
    fn eclipse_rm_step22(device_instance: NvU32, out: *mut GrThreads) -> NV_STATUS;
}

extern "C" {
    fn eclipse_rm_step23(device_instance: NvU32, out: *mut GrThreads) -> NV_STATUS;
}

/// Runs step-22: chip-scale grid — 68 CTAs x 32 threads (2176 threads over
/// all 34 SMs), out[gid] = gid*3+7, CPU-verified per slot. Same result
/// shape as step-21. Idempotent once RELEASE0 + all 2176 slots verify.
pub fn step22(device_instance: u32) -> Result<GrThreads, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut out = GrThreads {
        lookup_status: 0xFFFF_FFFF,
        map_status: 0xFFFF_FFFF,
        token_status: 0xFFFF_FFFF,
        submit_status: 0xFFFF_FFFF,
        fence_status: 0xFFFF_FFFF,
        sem_status: 0xFFFF_FFFF,
        verify_status: 0xFFFF_FFFF,
        work_token: 0,
        runlist_id: 0,
        fence_iters: 0,
        sem_iters: 0,
        match_count: 0,
        first_bad_idx: 0xFFFF_FFFF,
        first_bad_val: 0,
        push_dwords: 0,
        reserved_pad: 0,
        kernel_va: 0,
        qmd_va: 0,
        out_va: 0,
        fault_ctrl_status: 0xFFFF_FFFF,
        fault_addr_hi: 0,
        fault_addr_lo: 0,
        fault_type: 0,
    };
    let status = unsafe { eclipse_rm_step22(device_instance, &mut out) };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

/// Runs step-23: integer SAXPY (y[i] = a*x[i] + y[i]) over 32 threads with
/// real global loads (LDG), CPU-verified per element. Reuses the GrThreads
/// result shape (matchCount over 32). Idempotent once release+verify pass.
pub fn step23(device_instance: u32) -> Result<GrThreads, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut out = GrThreads {
        lookup_status: 0xFFFF_FFFF,
        map_status: 0xFFFF_FFFF,
        token_status: 0xFFFF_FFFF,
        submit_status: 0xFFFF_FFFF,
        fence_status: 0xFFFF_FFFF,
        sem_status: 0xFFFF_FFFF,
        verify_status: 0xFFFF_FFFF,
        work_token: 0,
        runlist_id: 0,
        fence_iters: 0,
        sem_iters: 0,
        match_count: 0,
        first_bad_idx: 0xFFFF_FFFF,
        first_bad_val: 0,
        push_dwords: 0,
        reserved_pad: 0,
        kernel_va: 0,
        qmd_va: 0,
        out_va: 0,
        fault_ctrl_status: 0xFFFF_FFFF,
        fault_addr_hi: 0,
        fault_addr_lo: 0,
        fault_type: 0,
    };
    let status = unsafe { eclipse_rm_step23(device_instance, &mut out) };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

/// Mirror of `EclipseGrBench` (vendor/eclipse_rm_init.c): the GIOPS
/// benchmark result. Field order/types MUST match the C struct exactly.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GrBench {
    pub lookup_status: NvU32,
    pub map_status: NvU32,
    pub token_status: NvU32,
    pub submit_status: NvU32,
    pub sem_status: NvU32,
    pub num_threads: NvU32,
    pub imads_per_thread: NvU32,
    pub push_dwords: NvU32,
    pub sem_iters: NvU32,
    pub reserved_pad: NvU32,
    pub t0_ns: u64,
    pub t1_ns: u64,
    pub elapsed_ns: u64,
    pub total_ops: u64,
    pub kernel_va: u64,
    pub qmd_va: u64,
}

extern "C" {
    fn eclipse_rm_bench(device_instance: NvU32, out: *mut GrBench) -> NV_STATUS;
}

/// Runs the integer-ALU GIOPS benchmark: a big grid of dependent-IMAD
/// chains, timed with the GPU PTIMER. Idempotent (cached after the first
/// run). Requires step17 first.
pub fn bench(device_instance: u32) -> Result<GrBench, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut out = GrBench {
        lookup_status: 0xFFFF_FFFF,
        map_status: 0xFFFF_FFFF,
        token_status: 0xFFFF_FFFF,
        submit_status: 0xFFFF_FFFF,
        sem_status: 0xFFFF_FFFF,
        num_threads: 0,
        imads_per_thread: 0,
        push_dwords: 0,
        sem_iters: 0,
        reserved_pad: 0,
        t0_ns: 0,
        t1_ns: 0,
        elapsed_ns: 0,
        total_ops: 0,
        kernel_va: 0,
        qmd_va: 0,
    };
    let status = unsafe { eclipse_rm_bench(device_instance, &mut out) };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

/// Mirror of `EclipseGrEdid` (vendor/eclipse_rm_init.c): real EDID/connector
/// query via NV04_DISPLAY_COMMON + NV0073 GET_SUPPORTED/GET_CONNECT_STATE/
/// GET_EDID_V2/GET_CONNECTOR_DATA. 208 bytes: 10 u32 + edid_head[32] +
/// 2 u32 + 2x [u32; 16].
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GrEdid {
    pub alloc_status: NvU32,
    pub supported_status: NvU32,
    pub display_mask: NvU32,
    pub display_mask_ddc: NvU32,
    pub connect_status: NvU32,
    pub connected_mask: NvU32,
    pub edid_status: NvU32,
    pub edid_display_id: NvU32,
    pub edid_size: NvU32,
    pub edid_valid: NvU32,
    pub edid_head: [u8; 32],
    pub conn_type_status: NvU32,
    pub conn_type_count: NvU32,
    pub conn_type_display_id: [NvU32; 16],
    /// NV0073_CTRL_SPECIFIC_CONNECTOR_DATA_TYPE_* per output.
    pub conn_type: [NvU32; 16],
}

#[cfg(nvrm_real)]
extern "C" {
    fn eclipse_rm_edid(device_instance: NvU32, out: *mut GrEdid) -> NV_STATUS;
}

/// Hosted (libos) builds have no RM C objects to link: `build.rs` only
/// compiles the NVIDIA sources for `nvrm_real`. These two entry
/// points are the only ones reachable from hosted code (procfs `gpuedid`
/// and the HDA driver's HDMI audio kick), so they get an explicit
/// "no GPU here" answer instead of an undefined symbol at link time.
#[cfg(not(nvrm_real))]
unsafe fn eclipse_rm_edid(_device_instance: NvU32, _out: *mut GrEdid) -> NV_STATUS {
    NV_ERR_NOT_SUPPORTED
}

/// Real display query: which outputs exist, which are connected, and the
/// EDID of the first connected one. Read-only (never programs the display
/// engine). Requires step16 first.
pub fn edid(device_instance: u32) -> Result<GrEdid, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut out = GrEdid {
        alloc_status: 0xFFFF_FFFF,
        supported_status: 0xFFFF_FFFF,
        display_mask: 0,
        display_mask_ddc: 0,
        connect_status: 0xFFFF_FFFF,
        connected_mask: 0,
        edid_status: 0xFFFF_FFFF,
        edid_display_id: 0,
        edid_size: 0,
        edid_valid: 0,
        edid_head: [0u8; 32],
        conn_type_status: 0xFFFF_FFFF,
        conn_type_count: 0,
        conn_type_display_id: [0u32; 16],
        conn_type: [0u32; 16],
    };
    let status = unsafe { eclipse_rm_edid(device_instance, &mut out) };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

#[cfg(nvrm_real)]
extern "C" {
    fn eclipse_rm_connect_state(device_instance: NvU32, connected: *mut NvU32) -> NV_STATUS;
    fn eclipse_rm_edid_forget(device_instance: NvU32);
}

/// Which outputs of this GPU have a monitor now: one real detection pass
/// over the outputs [`edid`] found, with no EDID read. What the DRM output
/// poll runs to see a monitor come or go. Fails until [`edid`] has answered
/// once for this GPU; always fails in a hosted build.
pub fn connect_state(device_instance: u32) -> Result<u32, NV_STATUS> {
    #[cfg(nvrm_real)]
    {
        let _gate = RmGate::lock();
        let mut mask = 0;
        let status = unsafe { eclipse_rm_connect_state(device_instance, &mut mask) };
        if status == NV_OK {
            Ok(mask)
        } else {
            Err(status)
        }
    }
    #[cfg(not(nvrm_real))]
    {
        let _ = device_instance;
        Err(NV_ERR_NOT_SUPPORTED)
    }
}

/// A monitor came or went: the next [`edid`] asks the RM again instead of
/// replaying the answer it cached for the boot.
pub fn edid_forget(device_instance: u32) {
    #[cfg(nvrm_real)]
    unsafe {
        eclipse_rm_edid_forget(device_instance)
    }
    #[cfg(not(nvrm_real))]
    let _ = device_instance;
}

/// Mirror of `EclipseHdmiAudioOut` (vendor/eclipse_rm_init.c): result of the
/// HDMI/DP audio enable pass (ELD push + audio packet enable per display).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HdmiAudioOut {
    pub attempted_mask: NvU32,
    pub eld_ok_mask: NvU32,
    pub enable_ok_mask: NvU32,
    pub gcp_ok_mask: NvU32,
    pub last_eld_status: NvU32,
    pub last_enable_status: NvU32,
    pub sad_count: NvU32,
    pub max_freq: NvU32,
}

#[cfg(nvrm_real)]
extern "C" {
    fn eclipse_rm_hdmi_audio(
        device_instance: NvU32,
        display_mask: NvU32,
        hdmi_mask: NvU32,
        force: NvBool,
        out: *mut HdmiAudioOut,
    ) -> NV_STATUS;
}

/// See [`eclipse_rm_edid`]'s hosted stub.
#[cfg(not(nvrm_real))]
unsafe fn eclipse_rm_hdmi_audio(
    _device_instance: NvU32,
    _display_mask: NvU32,
    _hdmi_mask: NvU32,
    _force: NvBool,
    _out: *mut HdmiAudioOut,
) -> NV_STATUS {
    NV_ERR_NOT_SUPPORTED
}

/// Enable HDMI/DP audio on the connected outputs in `display_mask`: builds an
/// ELD from each display's EDID, pushes it to the GPU's HDA codec
/// (SET_ELD_AUDIO_CAPS, PD=1/ELDV=1) and turns on audio packet transmission
/// (SET_HDMI_ENABLE + SET_AUDIO_ENABLE + HDMI/DP unmute; plus a GCP
/// un-mute for the TMDS outputs in `hdmi_mask`). Requires the display
/// query ([`edid`]) to have run first so the RM DispCommon handles exist.
/// Cached after the first successful ELD push unless `force` is set (stream
/// start re-sends unmute: GOP never enables audio, and a first pass can
/// land before the head is scanning out).
pub fn hdmi_audio(
    device_instance: u32,
    display_mask: u32,
    hdmi_mask: u32,
    force: bool,
) -> Result<HdmiAudioOut, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut out = HdmiAudioOut::default();
    let status = unsafe {
        eclipse_rm_hdmi_audio(
            device_instance,
            display_mask,
            hdmi_mask,
            if force { 1 } else { 0 },
            &mut out,
        )
    };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

/// Fetches the GSP-reported interrupt kernel table (boxed: ~2 KiB).
pub fn intr_table(device_instance: u32) -> Result<alloc::boxed::Box<IntrTable>, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut out = alloc::boxed::Box::new(IntrTable {
        ctrl_status: 0,
        table_len: 0,
        entries: [IntrTableEntry {
            engine_idx: 0,
            pmc_intr_mask: 0,
            vector_stall: 0,
            vector_non_stall: 0,
        }; 128],
    });
    let status = unsafe { eclipse_rm_intr_table(device_instance, &mut *out) };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

/// Mirror of `EclipseStateInitResult` (vendor/eclipse_rm_init.c): per-phase
/// NV_STATUS of the real RmInitAdapter device bring-up. `0xFFFFFFFF` means
/// the phase was not reached (an earlier phase failed).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct StateInitResult {
    pub pre_init_status: NvU32,
    pub init_status: NvU32,
    pub load_status: NvU32,
}

extern "C" {
    fn eclipse_rm_state_init(device_instance: NvU32, out: *mut StateInitResult) -> NV_STATUS;
}

/// Runs gpumgrStatePreInitGpu / StateInitGpu / StateLoadGpu on an attached,
/// GSP-booted GPU -- the rest of the real RmInitAdapter sequence.
pub fn state_init(device_instance: u32) -> Result<StateInitResult, NV_STATUS> {
    let _gate = RmGate::try_lock();
    let mut out = StateInitResult {
        pre_init_status: 0xFFFF_FFFF,
        init_status: 0xFFFF_FFFF,
        load_status: 0xFFFF_FFFF,
    };
    let status = unsafe { eclipse_rm_state_init(device_instance, &mut out) };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

/// Mirror of `EclipseStep10Result` (vendor/eclipse_rm_init.c): per-phase
/// NV_STATUS of the first real copy-engine data movement (CE memset A,
/// CE memset B=poison, CE copy A->B, CPU readback verify of B through BAR2)
/// on the state-loaded GPU. `0xFFFFFFFF` = phase not reached.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Step10Result {
    pub ce_utils_status: NvU32,
    pub alloc_a_status: NvU32,
    pub alloc_b_status: NvU32,
    pub poison_status: NvU32,
    pub memset_status: NvU32,
    pub copy_status: NvU32,
    pub verify_status: NvU32,
    pub buffer_size: NvU64,
    pub pa_a: NvU64,
    pub pa_b: NvU64,
    pub pattern: NvU32,
    pub poison: NvU32,
    pub dwords_checked: NvU32,
    pub mismatch_count: NvU32,
    pub first_mismatch_idx: NvU32,
    pub first_mismatch_val: NvU32,
}

extern "C" {
    fn eclipse_rm_step10(device_instance: NvU32, out: *mut Step10Result) -> NV_STATUS;

    fn eclipse_rm_mark_console_gpu(
        device_instance: NvU32,
        console_size: NvU64,
        console_at_bar1_base: u8,
    ) -> NV_STATUS;

    fn eclipse_rm_preserve_bar1_console(device_instance: NvU32, console_size: NvU64) -> NV_STATUS;

    fn eclipse_rm_bar1_recover(device_instance: NvU32, out: *mut Bar1Fault) -> NV_STATUS;
}

/// What the MMU had latched for a BAR fault when [`bar1_recover`] looked,
/// whether BAR1 reached VRAM, and whether BAR1 was rebound. Mirrors
/// `EclipseBar1Fault`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bar1Fault {
    /// `NV_VIRTUAL_FUNCTION_PRIV_BAR1_BLOCK`.
    pub bar1_block: u32,
    /// `MMU_FAULT_STATUS`: bit 31 a latched fault, bits 3:0 BAR faults
    /// dropped behind one.
    pub status: u32,
    /// The faulting virtual address, low and high halves.
    pub addr_lo: u32,
    pub addr_hi: u32,
    /// `MMU_FAULT_INST_LO`: the instance block of the faulting context.
    pub inst_lo: u32,
    /// `MMU_FAULT_INFO`: engine, client and access type.
    pub info: u32,
    /// What the BAR1 rebind returned, [`NO_REBIND`] when none ran.
    pub rebind_status: u32,
    /// `NV_VIRTUAL_FUNCTION_PRIV_BIND_STATUS` before any rebind: bit 0 a
    /// BAR1 bind waiting to be sent, bit 1 one outstanding to FB.
    pub bind_status: u32,
    /// The same after the rebind, [`NO_REBIND`] when none ran.
    pub bind_status_after: u32,
    /// `BAR1_*` flags.
    pub flags: u32,
    /// VRAM 0 read by the CPU through BAR1 0, before any rebind.
    pub bar1_word: u32,
    /// VRAM 0 read through the BAR0 PRAMIN window, which bypasses BAR1.
    pub vram_word: u32,
    /// VRAM 0 through BAR1 0 after the rebind, [`NO_REBIND`] when none ran.
    pub bar1_word_after: u32,
    pub pad: [u32; 3],
}

const _: () = assert!(core::mem::size_of::<Bar1Fault>() == 64);

/// [`Bar1Fault::rebind_status`] when no rebind ran.
pub const NO_REBIND: u32 = u32::MAX;

/// [`Bar1Fault::flags`]: the console was asked to be kept at BAR1 0.
pub const BAR1_CONSOLE_REQUESTED: u32 = 0x1;
/// [`Bar1Fault::flags`]: `kbusInitBar1` did map it there.
pub const BAR1_CONSOLE_MAPPED: u32 = 0x2;
/// [`Bar1Fault::flags`]: `bar1_word` and `vram_word` were read.
pub const BAR1_PROBED: u32 = 0x4;
/// [`Bar1Fault::flags`]: BAR1 is in physical mode.
pub const BAR1_PHYSICAL: u32 = 0x8;

/// What a BAR access answers when the GPU could not complete it.
fn pri_error(v: u32) -> bool {
    v & 0xFFFF_FF00 == 0xBAD0_AC00
}

impl Bar1Fault {
    /// Whether BAR1 was rebound: the MMU had a fault latched, or BAR1 read
    /// the GPU's error answer.
    pub fn faulted(&self) -> bool {
        self.rebind_status != NO_REBIND
    }

    /// Whether BAR1 is fine as far as this check can tell: nothing needed a
    /// rebind, and where it was read it gave what VRAM holds.
    pub fn healthy(&self) -> bool {
        !self.faulted() && (self.flags & BAR1_PROBED == 0 || self.bar1_word == self.vram_word)
    }

    /// One log line with everything the check saw. `tag` says where it ran.
    pub fn describe(&self, tag: &str) -> alloc::string::String {
        use core::fmt::Write;
        let mut s = alloc::format!(
            "[{}] BAR1: BAR1_BLOCK {:#010x} ({}), BIND_STATUS {:#x}; consola en BAR1 0: {}",
            tag,
            self.bar1_block,
            if self.flags & BAR1_PHYSICAL != 0 {
                "fisica"
            } else {
                "virtual"
            },
            self.bind_status,
            match (
                self.flags & BAR1_CONSOLE_REQUESTED != 0,
                self.flags & BAR1_CONSOLE_MAPPED != 0
            ) {
                (_, true) => "mapeada",
                (true, false) => "pedida pero el RM no la mapeo",
                (false, false) => "no pedida",
            }
        );
        if self.flags & BAR1_PROBED != 0 {
            let _ = write!(
                s,
                "; VRAM 0 por BAR1 {:#010x}, por PRAMIN {:#010x} ({})",
                self.bar1_word,
                self.vram_word,
                if pri_error(self.bar1_word) {
                    "BAR1 en fallo"
                } else if self.bar1_word == self.vram_word {
                    "coinciden"
                } else {
                    "BAR1 no llega a la VRAM"
                }
            );
        }
        if self.status != 0 || self.faulted() {
            let _ = write!(
                s,
                "; fallo de MMU: estado {:#010x}, direccion {:#x}, inst {:#010x}, info {:#010x}",
                self.status,
                (u64::from(self.addr_hi) << 32) | u64::from(self.addr_lo),
                self.inst_lo,
                self.info
            );
        }
        if self.faulted() {
            if self.rebind_status == NV_OK {
                s.push_str("; BAR1 rebindeada");
            } else {
                let _ = write!(
                    s,
                    "; el rebind de BAR1 fallo, NV_STATUS={:#x}",
                    self.rebind_status
                );
            }
            let _ = write!(s, ", BIND_STATUS despues {:#x}", self.bind_status_after);
            if self.flags & BAR1_PROBED != 0 {
                let _ = write!(
                    s,
                    ", BAR1 lee ahora {:#010x} ({})",
                    self.bar1_word_after,
                    if self.bar1_word_after == self.vram_word {
                        "recuperada"
                    } else {
                        "sigue sin llegar a la VRAM"
                    }
                );
            }
        }
        s
    }
}

/// The BAR fault handling the RM does from its interrupt handler on Linux,
/// which Eclipse never runs: if the MMU latched a fault, rebind BAR1 and clear
/// it. A BAR1 left faulted answers every access with `0xBAD0ACxx` -- on the
/// console card, the USERD of every channel. Cheap; safe to call any time
/// after the GSP boot.
pub fn bar1_recover(device_instance: u32) -> Result<Bar1Fault, NV_STATUS> {
    let _gate = RmGate::try_lock();
    let mut out = Bar1Fault {
        rebind_status: NO_REBIND,
        bind_status_after: NO_REBIND,
        bar1_word_after: NO_REBIND,
        ..Default::default()
    };
    let status = unsafe { eclipse_rm_bar1_recover(device_instance, &mut out) };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

// ---------------------------------------------------------------------
// The CE entry points of the vendored RM, behind one seam.
//
// Everything else in this file calls `eclipse_rm_*` directly, which is why
// none of it had ever run outside a real GPU: those symbols only exist once
// `build.rs` compiles NVIDIA's C, and what is behind them talks to hardware.
// The CE family is the one that runs every single frame -- it is the present
// path -- and the Rust around it carries two rules that cost real debugging to
// find: the gate is held across the SUBMIT and across each look at how the copy
// is doing, but open between looks (holding it across a 100 ms CE wait starved
// TLB shootdowns and blocked NVK `GEM_NEW`), and `ce_finish` decides which of
// three statuses the caller sees.
//
// So the calls go through this module instead of straight through the FFI. On
// the kernel side it is the same `unsafe` call it always was, inlined to
// nothing; under `cfg(test)` it is a double that records what was called, in
// what order, and -- the point -- whether the gate was held at the time.
//
// The double is deliberately NOT a set of `#[no_mangle] extern "C"` stand-ins:
// those collide with the vendored C in the same rlib the moment the submodule
// is checked out (`duplicate symbol: eclipse_rm_*`), which is exactly how
// `drivers` ended up impossible to link. A plain module boundary cannot
// collide with anything.
//
// The wrappers are `unsafe fn`, not safe ones. They take raw physical
// addresses and hand them to a DMA engine, so the preconditions below are
// real and unchecked: a wrong `src_sysmem_pa` makes the CE read arbitrary
// RAM, and a wrong `dst_host_pa` makes it WRITE arbitrary RAM, from a
// bus master the MMU does not constrain. Before this seam existed every one
// of these calls sat in an `unsafe` block at the call site; keeping them
// `unsafe fn` keeps that same keyword in that same place instead of hiding
// the boundary one module deeper.
//
// # Safety
//
// The C side already rejects, with `NV_ERR_INVALID_ARGUMENT` and without
// touching memory, every argument it can actually check: a zero `size`, a
// zero `row_bytes` or `line_count`, a `row_bytes` larger than either pitch,
// a pitch above 0x7FFF_FFFF, and a GPU that is absent or not yet stateful.
// Those are ordinary error returns, not undefined behaviour, so they are NOT
// what these functions are unsafe about.
//
// What it cannot check, and what the caller therefore has to guarantee, is
// that the addresses mean what they say -- nothing in the RM or the MMU can
// tell a legitimate physical address from a plausible one:
//
// * `src_sysmem_pa` must be the physical base of a mapped host range of at
//   least `size` bytes, and must stay mapped until the work the submit
//   returns has completed, because the engine reads it asynchronously.
// * `dst_fb_vram_offset` must be a VRAM offset, and `dst_host_pa` a host
//   physical address, each addressing at least `size` bytes this GPU is
//   allowed to WRITE.
// * For the pitched 2D form, with `line_count >= 1` and `row_bytes >= 1`
//   (the callee having rejected zero already), the last byte each side
//   touches is `base + (line_count - 1) * pitch + row_bytes`, and both must
//   stay inside their range and must not wrap the address width.
// ---------------------------------------------------------------------
#[cfg(not(test))]
mod ce_rm {
    use super::*;

    extern "C" {
        fn eclipse_rm_ce_blit(
            gpu_instance: NvU32,
            dst_fb_vram_offset: NvU64,
            src_sysmem_pa: NvU64,
            size: NvU64,
            work_id: *mut NvU64,
        ) -> NV_STATUS;

        fn eclipse_rm_ce_fill_fb(
            gpu_instance: NvU32,
            fb_vram_offset: NvU64,
            size: NvU64,
            pattern: NvU32,
        ) -> NV_STATUS;

        fn eclipse_rm_ce_fill_fb_p2p(
            gpu_instance: NvU32,
            dst_host_pa: NvU64,
            size: NvU64,
            pattern: NvU32,
        ) -> NV_STATUS;

        fn eclipse_rm_ce_blit_p2p(
            gpu_instance: NvU32,
            dst_host_pa: NvU64,
            src_sysmem_pa: NvU64,
            size: NvU64,
            work_id: *mut NvU64,
        ) -> NV_STATUS;

        fn eclipse_rm_ce_blit_p2p_2d(
            gpu_instance: NvU32,
            dst_host_pa: NvU64,
            dst_pitch: NvU32,
            src_sysmem_pa: NvU64,
            src_pitch: NvU32,
            row_bytes: NvU32,
            line_count: NvU32,
            work_id: *mut NvU64,
        ) -> NV_STATUS;

        fn eclipse_rm_ce_poll(
            gpu_instance: NvU32,
            submitted_work_id: NvU64,
            done: *mut NvU32,
        ) -> NV_STATUS;

        fn eclipse_rm_ce_release_inflight() -> NV_STATUS;
    }

    #[inline]
    pub unsafe fn blit(
        gpu: u32,
        dst_fb_vram_offset: u64,
        src_sysmem_pa: u64,
        size: u64,
    ) -> (NV_STATUS, u64) {
        let mut work_id = 0u64;
        let status = unsafe {
            eclipse_rm_ce_blit(gpu, dst_fb_vram_offset, src_sysmem_pa, size, &mut work_id)
        };
        (status, work_id)
    }

    #[inline]
    pub unsafe fn fill_fb(gpu: u32, fb_vram_offset: u64, size: u64, pattern: u32) -> NV_STATUS {
        unsafe { eclipse_rm_ce_fill_fb(gpu, fb_vram_offset, size, pattern) }
    }

    #[inline]
    pub unsafe fn fill_fb_p2p(gpu: u32, dst_host_pa: u64, size: u64, pattern: u32) -> NV_STATUS {
        unsafe { eclipse_rm_ce_fill_fb_p2p(gpu, dst_host_pa, size, pattern) }
    }

    #[inline]
    pub unsafe fn blit_p2p(
        gpu: u32,
        dst_host_pa: u64,
        src_sysmem_pa: u64,
        size: u64,
    ) -> (NV_STATUS, u64) {
        let mut work_id = 0u64;
        let status =
            unsafe { eclipse_rm_ce_blit_p2p(gpu, dst_host_pa, src_sysmem_pa, size, &mut work_id) };
        (status, work_id)
    }

    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub unsafe fn blit_p2p_2d(
        gpu: u32,
        dst_host_pa: u64,
        dst_pitch: u32,
        src_sysmem_pa: u64,
        src_pitch: u32,
        row_bytes: u32,
        line_count: u32,
    ) -> (NV_STATUS, u64) {
        let mut work_id = 0u64;
        let status = unsafe {
            eclipse_rm_ce_blit_p2p_2d(
                gpu,
                dst_host_pa,
                dst_pitch,
                src_sysmem_pa,
                src_pitch,
                row_bytes,
                line_count,
                &mut work_id,
            )
        };
        (status, work_id)
    }

    #[inline]
    pub unsafe fn poll(gpu: u32, work_id: u64) -> (NV_STATUS, bool) {
        let mut done = 0;
        let status = unsafe { eclipse_rm_ce_poll(gpu, work_id, &mut done) };
        (status, done != 0)
    }

    #[inline]
    pub unsafe fn release_inflight() -> NV_STATUS {
        unsafe { eclipse_rm_ce_release_inflight() }
    }
}

/// The test double for [`ce_rm`]. It answers whatever the test programmed and
/// records every call with **whether [`RM_CALL_GATE`] was held at the time**,
/// which is the only way to check from outside that every call runs under it.
/// That it is open in between shows by itself: taking it twice never returns.
///
/// The recording is thread-local, so two tests running at once never see each
/// other's calls; the gate itself is a process-global, so anything *asserting*
/// about it takes [`gate_test_turnstile`].
#[cfg(test)]
mod ce_rm {
    use super::*;
    use alloc::vec::Vec;
    use core::cell::{Cell, RefCell};
    use core::sync::atomic::Ordering;

    /// One recorded call: what, whether the gate was held, and the arguments
    /// that reached the RM (so a test can tell a dropped or swapped argument
    /// from a correct one).
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Call {
        pub what: &'static str,
        pub gate_held: bool,
        pub args: Vec<u64>,
    }

    std::thread_local! {
        static CALLS: RefCell<Vec<Call>> = const { RefCell::new(Vec::new()) };
        static SUBMIT_STATUS: Cell<NV_STATUS> = const { Cell::new(NV_OK) };
        static WAIT_STATUS: Cell<NV_STATUS> = const { Cell::new(NV_OK) };
        static RELEASE_STATUS: Cell<NV_STATUS> = const { Cell::new(NV_OK) };
        static WORK_ID: Cell<u64> = const { Cell::new(0) };
        static POLLS_LEFT: Cell<u64> = const { Cell::new(0) };
    }

    fn record(what: &'static str, args: Vec<u64>) {
        let gate_held = RM_CALL_GATE.load(Ordering::SeqCst);
        CALLS.with(|c| {
            c.borrow_mut().push(Call {
                what,
                gate_held,
                args,
            })
        });
    }

    /// Start a fresh recording, with the three statuses the CE path can return
    /// and the work id a submit hands back.
    pub fn arm(submit: NV_STATUS, wait: NV_STATUS, release: NV_STATUS, work_id: u64) {
        CALLS.with(|c| c.borrow_mut().clear());
        SUBMIT_STATUS.with(|c| c.set(submit));
        WAIT_STATUS.with(|c| c.set(wait));
        RELEASE_STATUS.with(|c| c.set(release));
        WORK_ID.with(|c| c.set(work_id));
        takes(0);
    }

    pub fn calls() -> Vec<Call> {
        CALLS.with(|c| c.borrow().clone())
    }

    /// The names in order, which is what most assertions are about. Reads the
    /// log in place: `calls()` would clone every `Call`, arguments included,
    /// to then throw all but the name away.
    pub fn sequence() -> Vec<&'static str> {
        CALLS.with(|c| c.borrow().iter().map(|call| call.what).collect())
    }

    fn submit(what: &'static str, args: Vec<u64>) -> (NV_STATUS, u64) {
        record(what, args);
        (SUBMIT_STATUS.with(|c| c.get()), WORK_ID.with(|c| c.get()))
    }

    pub unsafe fn blit(
        gpu: u32,
        dst_fb_vram_offset: u64,
        src_sysmem_pa: u64,
        size: u64,
    ) -> (NV_STATUS, u64) {
        submit(
            "blit",
            alloc::vec![gpu as u64, dst_fb_vram_offset, src_sysmem_pa, size],
        )
    }

    pub unsafe fn fill_fb(gpu: u32, fb_vram_offset: u64, size: u64, pattern: u32) -> NV_STATUS {
        record(
            "fill_fb",
            alloc::vec![gpu as u64, fb_vram_offset, size, pattern as u64],
        );
        SUBMIT_STATUS.with(|c| c.get())
    }

    pub unsafe fn fill_fb_p2p(gpu: u32, dst_host_pa: u64, size: u64, pattern: u32) -> NV_STATUS {
        record(
            "fill_fb_p2p",
            alloc::vec![gpu as u64, dst_host_pa, size, pattern as u64],
        );
        SUBMIT_STATUS.with(|c| c.get())
    }

    pub unsafe fn blit_p2p(
        gpu: u32,
        dst_host_pa: u64,
        src_sysmem_pa: u64,
        size: u64,
    ) -> (NV_STATUS, u64) {
        submit(
            "blit_p2p",
            alloc::vec![gpu as u64, dst_host_pa, src_sysmem_pa, size],
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub unsafe fn blit_p2p_2d(
        gpu: u32,
        dst_host_pa: u64,
        dst_pitch: u32,
        src_sysmem_pa: u64,
        src_pitch: u32,
        row_bytes: u32,
        line_count: u32,
    ) -> (NV_STATUS, u64) {
        submit(
            "blit_p2p_2d",
            alloc::vec![
                gpu as u64,
                dst_host_pa,
                dst_pitch as u64,
                src_sysmem_pa,
                src_pitch as u64,
                row_bytes as u64,
                line_count as u64
            ],
        )
    }

    pub unsafe fn poll(gpu: u32, work_id: u64) -> (NV_STATUS, bool) {
        record("poll", alloc::vec![gpu as u64, work_id]);
        let left = POLLS_LEFT.with(|c| c.replace(c.get().saturating_sub(1)));
        (WAIT_STATUS.with(|c| c.get()), left == 0)
    }

    /// The copy is over after `polls` looks that say it is not.
    pub fn takes(polls: u64) {
        POLLS_LEFT.with(|c| c.set(polls));
    }

    pub unsafe fn release_inflight() -> NV_STATUS {
        record("release", alloc::vec![]);
        RELEASE_STATUS.with(|c| c.get())
    }
}

/// Declares a GPU as the primary/console device to RM, NVIDIA's own way
/// (PDB_PROP_GPU_PRIMARY_DEVICE + BAR1-console preservation + reserved
/// console display memory -- what Linux's RmDeterminePrimaryDevice /
/// RmSetConsolePreservationParams do right before kgspInitRm). Must be
/// called BEFORE `init_gsp` so the SET_GUEST_SYSTEM_INFO RPC reports
/// `bIsPrimary = true` to the GSP.
pub fn mark_console_gpu(
    device_instance: u32,
    console_size: u64,
    console_at_bar1_base: bool,
) -> Result<(), NV_STATUS> {
    let _gate = RmGate::try_lock();
    let status = unsafe {
        eclipse_rm_mark_console_gpu(device_instance, console_size, console_at_bar1_base as u8)
    };
    if status == NV_OK {
        Ok(())
    } else {
        Err(status)
    }
}

/// Keep the boot console mapped at the base of BAR1 when the state load puts
/// BAR1 into virtual mode, as Linux's `bPreserveBar1ConsoleEnabled` does --
/// without the identity declaration `mark_console_gpu` makes before the GSP
/// boot. Must be called after the RM attach and BEFORE `state_init`; see
/// `eclipse_rm_preserve_bar1_console` for why a console card needs it.
pub fn preserve_bar1_console(device_instance: u32, console_size: u64) -> Result<(), NV_STATUS> {
    let _gate = RmGate::try_lock();
    let status = unsafe { eclipse_rm_preserve_bar1_console(device_instance, console_size) };
    if status == NV_OK {
        Ok(())
    } else {
        Err(status)
    }
}

/// Runs the step-10 CE memset/copy + readback-verify test against the
/// state-loaded GPU (requires a successful `state_init` first).
pub fn step10(device_instance: u32) -> Result<Step10Result, NV_STATUS> {
    let _gate = RmGate::try_lock();
    let mut out = Step10Result {
        ce_utils_status: 0xFFFF_FFFF,
        alloc_a_status: 0xFFFF_FFFF,
        alloc_b_status: 0xFFFF_FFFF,
        poison_status: 0xFFFF_FFFF,
        memset_status: 0xFFFF_FFFF,
        copy_status: 0xFFFF_FFFF,
        verify_status: 0xFFFF_FFFF,
        buffer_size: 0,
        pa_a: 0,
        pa_b: 0,
        pattern: 0,
        poison: 0,
        dwords_checked: 0,
        mismatch_count: 0,
        first_mismatch_idx: 0,
        first_mismatch_val: 0,
    };
    let status = unsafe { eclipse_rm_step10(device_instance, &mut out) };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

/// CE-copy from a pre-existing host-sysmem physical range (the compositor's
/// dumb buffer at `src_sysmem_pa`) into the GOP scanout framebuffer in VRAM
/// (at `dst_fb_vram_offset`) via the persistent CeUtils channel.
///
/// On TU10x, BAR1 is a linear window onto VRAM from offset 0, so:
/// `dst_fb_vram_offset = boot_fb_phys_cpu - bar1_phys`.
///
/// Submit and each look at the copy are under [`RmGate`]; the time between
/// looks is not. Holding the gate (and the RM GPU lock) across a 100 ms CE wait
/// starved TLB shootdowns and blocked NVK `GEM_NEW`. The caller should flush any CPU write-combining
/// writes to the dumb buffer first (the C implementation also calls
/// `osFlushCpuWriteCombineBuffer` internally as a belt-and-suspenders measure).
///
/// Returns the raw `NV_STATUS` from `ceutilsMemcopy` / the bounded wait
/// (`NV_OK` = `0` on success).
pub fn ce_blit(
    gpu_instance: u32,
    dst_fb_vram_offset: u64,
    src_sysmem_pa: u64,
    size: u64,
) -> NV_STATUS {
    let (submit, work_id) = {
        // [rpc-lock] Serialize submit with every other RM entry. A CE present
        // runs from scanout WHILE NVK allocates on another thread; without this
        // gate the two enter the RM concurrently and trip its API-lock
        // invariant (`Assertion failed: RPC locking violation @ rpc.c:9834`).
        // Wait happens AFTER this gate drops -- see `ce_finish`.
        let _gate = RmGate::lock();
        // Safety: NOT discharged here, and this `unsafe` block is where that
        // shows. `ce_blit` is a safe `pub fn` taking raw `u64` addresses it
        // does not and cannot validate, so it is only as sound as its
        // callers in `drivers` -- which get `src_sysmem_pa` from a pinned
        // dumb buffer and `dst_fb_vram_offset` from the BAR1 window. That
        // predates this seam; the seam only stopped hiding it. Tightening
        // these entry points to `unsafe fn` is a change across `drivers`,
        // not a comment. See `ce_rm`'s contract for what has to hold.
        unsafe { ce_rm::blit(gpu_instance, dst_fb_vram_offset, src_sysmem_pa, size) }
    };
    ce_finish(gpu_instance, submit, work_id)
}

/// How long a copy may take: a healthy full frame is a few milliseconds.
const CE_DEADLINE_NS: u64 = 100_000_000;
/// Below this, look again soon; above it, a copy is worth waiting for.
const CE_SOON_NS: u64 = 500_000;

/// Wait for an ASYNC CE submit, with the gate open between looks.
///
/// Each look takes the gate, short as it is. The whole wait used to run
/// without it, "only reading a semaphore", but the RM files its thread state
/// and TLS under a thread id that is the same for everyone here: with another
/// thread inside, both dropped the last reference to one TLS entry and both
/// freed it.
fn ce_wait(gpu_instance: u32, work_id: u64) -> NV_STATUS {
    let start = crate::hooks::clock_ns();
    loop {
        let (status, done) = {
            let _gate = RmGate::lock();
            // Safety: `work_id` came from a submit on this same `gpu_instance`
            // that returned NV_OK, and that is all this needs -- no caller
            // address is involved.
            unsafe { ce_rm::poll(gpu_instance, work_id) }
        };
        if status != NV_OK || done {
            return status;
        }
        // After the look: the time may have gone waiting for the gate, with
        // the copy long done.
        let waited = crate::hooks::clock_ns().saturating_sub(start);
        if waited >= CE_DEADLINE_NS {
            return NV_ERR_TIMEOUT;
        }
        crate::hooks::delay_us_or_spin(if waited < CE_SOON_NS { 10 } else { 50 });
    }
}

/// Wait for an ASYNC CE submit, then free stashed memdescs. `CE_PRESENT_WEDGED`
/// in the display driver still latches off on any non-`NV_OK` return.
fn ce_finish(gpu_instance: u32, submit: NV_STATUS, work_id: u64) -> NV_STATUS {
    if submit != NV_OK {
        return submit;
    }
    let wait = ce_wait(gpu_instance, work_id);
    let release = {
        let _gate = RmGate::lock();
        // Safety: no address; it frees what the submit stashed.
        unsafe { ce_rm::release_inflight() }
    };
    if wait != NV_OK {
        wait
    } else {
        release
    }
}

/// CE-memset the GOP scanout framebuffer to a solid colour via the persistent
/// CeUtils channel.  Use as a cheap visual test to confirm `fb_vram_offset`
/// is correct before wiring the full [`ce_blit`] path.
///
/// Only the **low byte** of `pattern` is written (CE `SET_REMAP_COMPONENTS`
/// byte-replication semantics, same as step-10).  Pass `0x00` for black,
/// `0xFF` for white.
///
/// Returns the raw `NV_STATUS` from `ceutilsMemset`.
pub fn ce_fill_fb(gpu_instance: u32, fb_vram_offset: u64, size: u64, pattern: u32) -> NV_STATUS {
    // [rpc-lock] See `ce_blit`: gate this RM entry so a CE op never races a
    // concurrent NVK allocation into the RM (rpc.c:9834 API-lock violation).
    let _gate = RmGate::lock();
    // Safety: as in `ce_blit` -- a safe `pub fn` over unvalidated addresses.
    unsafe { ce_rm::fill_fb(gpu_instance, fb_vram_offset, size, pattern) }
}

/// P2P variant of [`ce_fill_fb`]: CE-memset a raw HOST physical address
/// (`dst_host_pa`, e.g. the console GPU's scanout-FB BAR1 address) via THIS
/// GPU's CeUtils channel, using an ADDR_SYSMEM descriptor. Run on the compute
/// GPU with `dst_host_pa = boot_fb_phys` to paint the console GPU's screen over
/// PCIe peer-to-peer, without bringing up the (flaky) console GPU. If P2P is
/// blocked by the chipset (ACS), the CE still returns NV_OK but nothing lands.
pub fn ce_fill_fb_p2p(gpu_instance: u32, dst_host_pa: u64, size: u64, pattern: u32) -> NV_STATUS {
    // [rpc-lock] See `ce_blit`: gate this RM entry (rpc.c:9834 API-lock).
    let _gate = RmGate::lock();
    // Safety: as in `ce_blit` -- a safe `pub fn` over unvalidated addresses.
    unsafe { ce_rm::fill_fb_p2p(gpu_instance, dst_host_pa, size, pattern) }
}

/// P2P variant of [`ce_blit`]: CE-copy `src_sysmem_pa` (dumb buffer, RAM) to a
/// raw HOST physical address `dst_host_pa` (peer GPU BAR1) via THIS GPU's
/// CeUtils channel. Run on the compute GPU to present into the console GPU's
/// scanout FB over PCIe peer-to-peer.
pub fn ce_blit_p2p(
    gpu_instance: u32,
    dst_host_pa: u64,
    src_sysmem_pa: u64,
    size: u64,
) -> NV_STATUS {
    // [rpc-lock] Gate submit only; wait is outside -- see `ce_finish`.
    let (submit, work_id) = {
        let _gate = RmGate::lock();
        // Safety: as in `ce_blit` -- a safe `pub fn` over unvalidated addresses.
        unsafe { ce_rm::blit_p2p(gpu_instance, dst_host_pa, src_sysmem_pa, size) }
    };
    ce_finish(gpu_instance, submit, work_id)
}

/// Pitched 2D P2P variant of [`ce_blit_p2p`]: copies `line_count` rows of
/// `row_bytes` bytes from `src_sysmem_pa + r * src_pitch` (cacheable host RAM)
/// to `dst_host_pa + r * dst_pitch` (peer GPU BAR1) for `r` in 0..line_count.
///
/// Eliminates the CPU staging repack when src and dst pitches differ: the CE
/// reads directly from the compositor's buffer (fast cached DMA) and writes to
/// the console GPU's BAR1 (fast GPU-initiated PCIe writes).  Each row is
/// submitted ASYNC; the function waits once (bounded, 100 ms) on the last row,
/// with `RmGate` dropped so NVK can allocate during the poll.
pub fn ce_blit_p2p_2d(
    gpu_instance: u32,
    dst_host_pa: u64,
    dst_pitch: u32,
    src_sysmem_pa: u64,
    src_pitch: u32,
    row_bytes: u32,
    line_count: u32,
) -> NV_STATUS {
    // [rpc-lock] Gate submit only; wait is outside -- see `ce_finish`.
    let (submit, work_id) = {
        let _gate = RmGate::lock();
        // Safety: as in `ce_blit` -- a safe `pub fn` over unvalidated
        // addresses. `ce_rm`'s contract spells out the pitched bound both
        // ranges have to satisfy.
        unsafe {
            ce_rm::blit_p2p_2d(
                gpu_instance,
                dst_host_pa,
                dst_pitch,
                src_sysmem_pa,
                src_pitch,
                row_bytes,
                line_count,
            )
        }
    };
    ce_finish(gpu_instance, submit, work_id)
}

/// Mirror of `EclipseGemAlloc` (vendor/eclipse_rm_init.c).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GemAlloc {
    pub alloc_status: NvU32,
    pub h_memory: NvU32,
}

extern "C" {
    fn eclipse_rm_chan_notifier_pa(device_instance: NvU32, pa: *mut u64) -> NV_STATUS;
    fn eclipse_rm_class_alloc(
        device_instance: NvU32,
        ctx_idx: NvU32,
        class_id: NvU32,
        h_object: *mut NvU32,
        alloc_status: *mut NvU32,
    ) -> NV_STATUS;
    fn eclipse_rm_class_free(device_instance: NvU32, ctx_idx: NvU32, h_object: NvU32) -> NV_STATUS;
    fn eclipse_rm_gem_alloc(
        device_instance: NvU32,
        ctx_idx: NvU32,
        size: u64,
        b_sysmem: NvU32,
        out: *mut GemAlloc,
    ) -> NV_STATUS;
    fn eclipse_rm_gem_free(device_instance: NvU32, ctx_idx: NvU32, h_memory: NvU32) -> NV_STATUS;
    fn eclipse_rm_gem_client(
        device_instance: NvU32,
        ctx_idx: NvU32,
        h_client: *mut NvU32,
    ) -> NV_STATUS;
    fn eclipse_rm_write_memory(
        h_client: NvU32,
        h_memory: NvU32,
        offset: u64,
        src: *const u8,
        len: u64,
    ) -> NV_STATUS;
}

/// Backing store for the nouveau-uAPI `GEM_NEW`, in one of the two domains
/// nouveau exposes:
///
/// * `sysmem == false` -> VRAM (`NV01_MEMORY_LOCAL_USER`, the class `step17`
///   uses for USERD), i.e. `NOUVEAU_GEM_DOMAIN_VRAM`.
/// * `sysmem == true` -> host system memory (`NV01_MEMORY_SYSTEM`,
///   contiguous), i.e. `NOUVEAU_GEM_DOMAIN_GART`.
///
/// Both are needed: NVK's `nvkmd_nouveau_alloc_tiled_mem` picks exactly ONE
/// domain per allocation, so a GART request arrives with no VRAM bit at all.
///
/// Requires `step16` first (needs `hClient`/`hDevice`). Not idempotent or
/// cached: every call allocates a new object.
///
/// `ctx_idx` is the context of the process asking, and decides which RM client
/// OWNS the object. That is what `nvidia-smi` reports per process: its FB
/// column keeps only the memory whose `Memory->pDevice` is that client's
/// device, so an object allocated under the shared ladder client counts for
/// nobody. Every later call about this object -- [`gem_free`],
/// [`gem_map_cpu`], [`gem_fbmem_offset`], and `vm_bind_map`'s dup source --
/// has to name the SAME `ctx_idx`, or it looks the handle up in a client that
/// does not have it.
pub fn gem_alloc(
    device_instance: u32,
    ctx_idx: u32,
    size: u64,
    sysmem: bool,
) -> Result<GemAlloc, NV_STATUS> {
    let flags = if sysmem { GEM_ALLOC_SYSMEM } else { 0 };
    gem_alloc_with(device_instance, ctx_idx, size, flags)
}

/// What the RM itself says about this GPU's framebuffer heap, in KiB:
/// `(total, free)`.
///
/// For ONE caller: the line a refused VRAM `GEM_NEW` leaves in the dmesg.
/// «Not enough memory left.» is what Mesa and wgpu print for a whole family
/// of refusals that have nothing to do with memory, so without the card's own
/// free figure beside the size that was asked for, a person reading that line
/// cannot tell a full card from a ceiling inside this port. Read-only
/// (`NV2080_CTRL_CMD_FB_GET_INFO_V2`), and on the cold failure path only.
pub fn fb_heap(device_instance: u32) -> Result<(u32, u32), NV_STATUS> {
    let _gate = RmGate::lock();
    let mut total: NvU32 = 0;
    let mut free: NvU32 = 0;
    let status = unsafe { eclipse_rm_fb_heap(device_instance, &mut total, &mut free) };
    if status == NV_OK {
        Ok((total, free))
    } else {
        Err(status)
    }
}

extern "C" {
    fn eclipse_rm_fb_heap(
        device_instance: NvU32,
        out_total_kb: *mut NvU32,
        out_free_kb: *mut NvU32,
    ) -> NV_STATUS;
}

/// [`gem_alloc`]'s `sysmem` as the flag the C takes it as.
pub const GEM_ALLOC_SYSMEM: u32 = 1;
/// VRAM in one physical run: what [`gem_map_bar1`] maps, and what the display
/// can scan out from one offset.
pub const GEM_ALLOC_VRAM_CONTIGUOUS: u32 = 2;

/// [`gem_alloc`] with the C's flags: [`GEM_ALLOC_SYSMEM`], or
/// [`GEM_ALLOC_VRAM_CONTIGUOUS`], or 0 for VRAM the RM may scatter.
pub fn gem_alloc_with(
    device_instance: u32,
    ctx_idx: u32,
    size: u64,
    flags: u32,
) -> Result<GemAlloc, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut out = GemAlloc {
        alloc_status: 0xFFFF_FFFF,
        h_memory: 0,
    };
    let status = unsafe { eclipse_rm_gem_alloc(device_instance, ctx_idx, size, flags, &mut out) };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

/// Allocates an ENGINE CLASS OBJECT (3D/compute/copy/2D/inline) on the channel
/// of GPU context `ctx_idx`. This is what makes the RM/GSP build the engine's
/// channel context -- for GR classes, the golden context image, patch buffer
/// and global buffers, mapped into that channel's VAS. Without it the first
/// method of that class makes the engine load a context that was never built
/// *on that channel*, and the channel hangs (MMU fault attributed to the
/// engine on the compositor's singleton channel; a silent PBDMA stall one GP
/// entry short of the fence on a client channel).
///
/// `ctx_idx` MUST be the context whose EXEC will submit this class's methods:
/// 0 for the compositor (the step16/step17 singleton), or the GL client's own
/// `>= 1` from [`ctx_alloc`]. Routing a client's class to context 0's channel
/// (as this once did unconditionally) is exactly the bug that left NVK's client
/// channel with no GR context. Requires `step16`+`step17` (shared ladder base)
/// and, for `ctx_idx >= 1`, that context already built. Returns
/// `(h_object, alloc_status)`; the object is real only when `alloc_status == 0`.
pub fn class_alloc(
    device_instance: u32,
    ctx_idx: u32,
    class_id: u32,
) -> Result<(u32, u32), NV_STATUS> {
    let _gate = RmGate::lock();
    let mut h_object = 0u32;
    let mut alloc_status = 0xffff_ffffu32;
    let status = unsafe {
        eclipse_rm_class_alloc(
            device_instance,
            ctx_idx,
            class_id,
            &mut h_object,
            &mut alloc_status,
        )
    };
    crate::ctx_history::record(
        device_instance,
        ctx_idx,
        format_args!(
            "class_alloc {:#06x} -> {:#x} h={:#x} (alloc {:#x})",
            class_id, status, h_object, alloc_status
        ),
    );
    if status == NV_OK {
        Ok((h_object, alloc_status))
    } else {
        Err(status)
    }
}

/// Frees a class object from [`class_alloc`]. `ctx_idx` must be the one it was
/// allocated for: the handle lives in that context's client only.
pub fn class_free(device_instance: u32, ctx_idx: u32, h_object: u32) -> NV_STATUS {
    let _gate = RmGate::lock();
    let status = unsafe { eclipse_rm_class_free(device_instance, ctx_idx, h_object) };
    crate::ctx_history::record(
        device_instance,
        ctx_idx,
        format_args!("class_free h={:#x} -> {:#x}", h_object, status),
    );
    status
}

/// Physical address of the RM-backed channel's error notifier -- the 4 KiB
/// sysmem buffer `step17` registers as `hObjectError`, where the RM writes an
/// `NvNotification` when robust-channel recovery tears the channel down (MMU
/// fault / PBDMA error / GR exception). Pure memdesc bookkeeping, same recipe
/// as [`gem_map_cpu`]; the CALLER reads the page through its own memory
/// window (`crate::bus::phys_to_virt` on the drivers side). CPU-mapping it
/// through the RM's transfer surfaces instead is known to fault on this
/// hardware -- see the C function's comment.
pub fn chan_notifier_pa(device_instance: u32) -> Result<u64, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut pa = 0u64;
    let status = unsafe { eclipse_rm_chan_notifier_pa(device_instance, &mut pa) };
    if status == NV_OK && pa != 0 {
        Ok(pa)
    } else if status == NV_OK {
        Err(NV_ERR_GENERIC)
    } else {
        Err(status)
    }
}

/// Frees a GEM object allocated by [`gem_alloc`]. `ctx_idx` must be the one
/// the object was allocated with: the handle lives in that client.
pub fn gem_free(device_instance: u32, ctx_idx: u32, h_memory: u32) -> NV_STATUS {
    let _gate = RmGate::lock();
    unsafe { eclipse_rm_gem_free(device_instance, ctx_idx, h_memory) }
}

/// The RM client a GEM of context `ctx_idx` lives in -- the client a kernel
/// client names as the source when it dups that GEM into its own (nvkms
/// flipping to it). `None` before the context tables exist.
pub fn gem_client(device_instance: u32, ctx_idx: u32) -> Option<u32> {
    let _gate = RmGate::lock();
    let mut h_client = 0;
    let status = unsafe { eclipse_rm_gem_client(device_instance, ctx_idx, &mut h_client) };
    (status == NV_OK && h_client != 0).then_some(h_client)
}

/// Write `bytes` at `offset` into the memory object `h_memory` of the RM
/// client `h_client`, through the RM's BAR1 transfer. For a kernel client's
/// small surface that keeps no CPU mapping (nvkms's cursor image).
pub fn write_memory(h_client: u32, h_memory: u32, offset: u64, bytes: &[u8]) -> NV_STATUS {
    let _gate = RmGate::lock();
    unsafe {
        eclipse_rm_write_memory(
            h_client,
            h_memory,
            offset,
            bytes.as_ptr(),
            bytes.len() as u64,
        )
    }
}

/// Mirror of `EclipseGemMapCpu` (vendor/eclipse_rm_init.c).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GemMapCpu {
    pub lookup_status: NvU32,
    /// 0 (`ADDR_FBMEM`) when `phys_addr` is meaningful; any other value
    /// means the lookup itself succeeded but this object isn't vidmem, and
    /// `phys_addr`/`size` were left zeroed.
    pub address_space: NvU32,
    pub phys_addr: u64,
    pub size: u64,
}

extern "C" {
    fn eclipse_rm_gem_map_cpu(
        device_instance: NvU32,
        ctx_idx: NvU32,
        h_memory: NvU32,
        out: *mut GemMapCpu,
    ) -> NV_STATUS;
}

/// `NV_ADDRESS_SPACE` values (open-gpu-kernel-modules
/// `g_mem_desc_nvoc.h`): the aperture a memory descriptor lives in.
/// `eclipse_rm_gem_map_cpu` only fills `phys_addr` when the object is in
/// `ADDR_FBMEM`, because only then is the address BAR1-relative.
pub const ADDR_UNKNOWN: u32 = 0;
pub const ADDR_SYSMEM: u32 = 1;
pub const ADDR_FBMEM: u32 = 2;

/// Resolves `h_memory` (from [`gem_alloc`]) to the physical address a CPU can
/// reach it at -- through the GPU's BAR1 aperture for VRAM, or the plain host
/// physical address for GART. A pure RM bookkeeping query (no register
/// access, cannot hang). The caller still needs to check `.lookup_status == 0`
/// (this wrapper only reports the outer NV_STATUS, matching [`gem_alloc`]'s
/// own `.alloc_status` convention) and that `.address_space` is `ADDR_FBMEM`
/// (2) or `ADDR_SYSMEM` (1) -- NOT 0, which is `ADDR_UNKNOWN` -- before
/// trusting `.phys_addr`. The C side refuses a non-contiguous sysmem object,
/// since one physical address cannot describe a scattered allocation.
pub fn gem_map_cpu(
    device_instance: u32,
    ctx_idx: u32,
    h_memory: u32,
) -> Result<GemMapCpu, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut out = GemMapCpu {
        lookup_status: 0xFFFF_FFFF,
        address_space: 0xFFFF_FFFF,
        phys_addr: 0,
        size: 0,
    };
    let status = unsafe { eclipse_rm_gem_map_cpu(device_instance, ctx_idx, h_memory, &mut out) };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

/// Mirror of `EclipseGemBar1` (vendor/eclipse_rm_init.c).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct GemBar1 {
    /// `NV_OK` when `host_pa` maps the whole object.
    pub status: NvU32,
    /// BAR1 maps VRAM one to one on this GPU (no VA was allocated).
    pub physical: NvU32,
    pub bar1_offset: u64,
    pub length: u64,
    /// The CPU's address of the object's first byte: BAR1's base plus where
    /// the RM mapped it.
    pub host_pa: u64,
    /// The object's VRAM offset (`AT_GPU`).
    pub vram_offset: u64,
}

extern "C" {
    fn eclipse_rm_gem_map_bar1(
        device_instance: NvU32,
        ctx_idx: NvU32,
        h_memory: NvU32,
        max_bytes: u64,
        out: *mut GemBar1,
    ) -> NV_STATUS;
}

/// Map the VRAM object `h_memory` (a [`GEM_ALLOC_VRAM_CONTIGUOUS`]
/// allocation) into BAR1 for the CPU, through the RM, as Linux maps a buffer
/// that lives in VRAM. [`gem_free`] gives the mapping back. `max_bytes` caps
/// what this GPU's mappings hold together; over it `.status` is
/// `NV_ERR_NO_MEMORY` and nothing is mapped.
pub fn gem_map_bar1(
    device_instance: u32,
    ctx_idx: u32,
    h_memory: u32,
    max_bytes: u64,
) -> Result<GemBar1, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut out = GemBar1 {
        status: 0xFFFF_FFFF,
        ..GemBar1::default()
    };
    let status =
        unsafe { eclipse_rm_gem_map_bar1(device_instance, ctx_idx, h_memory, max_bytes, &mut out) };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

/// Mirror of `EclipseVmBind` (vendor/eclipse_rm_init.c).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct VmBind {
    pub virt_status: NvU32,
    pub map_status: NvU32,
    pub h_virt: NvU32,
    /// The context client's own reference to the bound GEM object, when the
    /// bind had to cross clients (every `ctx_idx >= 1` bind: the object lives
    /// in the shared client, the VA space in the context's own). It has to be
    /// handed back to [`vm_bind_unmap`], which frees it. 0 when no dup was
    /// needed, i.e. a `ctx_idx == 0` bind.
    pub h_dup: NvU32,
    pub actual_va: u64,
}

extern "C" {
    fn eclipse_rm_vm_bind_map(
        device_instance: NvU32,
        ctx_idx: NvU32,
        owner_ctx_idx: NvU32,
        h_memory: NvU32,
        size: u64,
        requested_va: u64,
        bo_offset: u64,
        pte_kind: NvU32,
        honour_compressed_kind: NvU32,
        out: *mut VmBind,
    ) -> NV_STATUS;
    fn eclipse_rm_vm_bind_unmap(
        device_instance: NvU32,
        ctx_idx: NvU32,
        h_virt: NvU32,
        h_dup: NvU32,
        size: u64,
        va: u64,
    ) -> NV_STATUS;
}

/// Maps `h_memory` (from [`gem_alloc`]) into the VAS of context `ctx_idx` at
/// `requested_va`, generalizing `step17`'s items 3+4. `ctx_idx` 0 is the
/// compositor's singleton VAS (`step16`); `ctx_idx >= 1` is a GL client's own
/// VAS from [`ctx_alloc`]. Requires that context's VAS allocated first.
///
/// `honour_compressed_kind` false (the default everywhere) lets the C glue
/// downgrade a compressible kind to its uncompressed pair. True asks for the
/// kind to reach the PTEs as given, so the RM derives the comptag line from
/// the physical address -- only sound on a GPU whose [`comptag_caps`] say so,
/// which is why the decision is the caller's and not this function's.
pub fn vm_bind_map(
    device_instance: u32,
    ctx_idx: u32,
    owner_ctx_idx: u32,
    h_memory: u32,
    size: u64,
    requested_va: u64,
    bo_offset: u64,
    pte_kind: u32,
    honour_compressed_kind: bool,
) -> Result<VmBind, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut out = VmBind {
        virt_status: 0xFFFF_FFFF,
        map_status: 0xFFFF_FFFF,
        h_virt: 0,
        h_dup: 0,
        actual_va: 0,
    };
    let status = unsafe {
        eclipse_rm_vm_bind_map(
            device_instance,
            ctx_idx,
            owner_ctx_idx,
            h_memory,
            size,
            requested_va,
            bo_offset,
            pte_kind,
            u32::from(honour_compressed_kind),
            &mut out,
        )
    };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

/// Unmaps and frees the VA range created by [`vm_bind_map`] (`h_virt` and
/// `h_dup` from its result, same `ctx_idx`/`size`/`actual_va`).
///
/// `ctx_idx` is not optional: `h_virt` and `h_dup` are handles in THAT
/// context's client and mean nothing in any other, so passing the wrong one
/// frees the wrong object or nothing at all.
pub fn vm_bind_unmap(
    device_instance: u32,
    ctx_idx: u32,
    h_virt: u32,
    h_dup: u32,
    size: u64,
    va: u64,
) -> NV_STATUS {
    let _gate = RmGate::lock();
    unsafe { eclipse_rm_vm_bind_unmap(device_instance, ctx_idx, h_virt, h_dup, size, va) }
}

/// Mirror of `EclipseExecSubmit` (vendor/eclipse_rm_init.c).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ExecSubmit {
    pub lookup_status: NvU32,
    pub map_status: NvU32,
    pub token_status: NvU32,
    pub submit_status: NvU32,
    pub work_token: NvU32,
    pub runlist_id: NvU32,
    pub gp_put_after: NvU32,
}

extern "C" {
    fn eclipse_rm_exec_submit(
        device_instance: NvU32,
        ctx_idx: NvU32,
        push_va: u64,
        push_len_bytes: NvU32,
        out: *mut ExecSubmit,
    ) -> NV_STATUS;
}

/// Submits `(push_va, push_len_bytes)` -- a pushbuffer the caller already
/// wrote (via a `vm_bind_map`ed GEM object) -- on the live `step17`/
/// `CHANNEL_ALLOC` channel, generalizing `step18`'s GP-entry/GPPut/doorbell
/// mechanics for arbitrary content instead of a hardcoded method stream.
/// Requires `step17` (or the nouveau-uAPI `CHANNEL_ALLOC`, which calls it)
/// first. `push_len_bytes` must be a non-zero multiple of 4.
pub fn exec_submit(
    device_instance: u32,
    ctx_idx: u32,
    push_va: u64,
    push_len_bytes: u32,
) -> Result<ExecSubmit, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut out = ExecSubmit {
        lookup_status: 0xFFFF_FFFF,
        map_status: 0xFFFF_FFFF,
        token_status: 0xFFFF_FFFF,
        submit_status: 0xFFFF_FFFF,
        work_token: 0,
        runlist_id: 0,
        gp_put_after: 0,
    };
    let status = unsafe {
        eclipse_rm_exec_submit(device_instance, ctx_idx, push_va, push_len_bytes, &mut out)
    };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

/// Mirror of `EclipseExecSignal` (vendor/eclipse_rm_init.c).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ExecSignal {
    pub lookup_status: NvU32,
    pub map_status: NvU32,
    pub token_status: NvU32,
    pub submit_status: NvU32,
    pub fence_submit_status: NvU32,
    pub fence_wait_status: NvU32,
    pub fence_value: NvU32,
    pub work_token: NvU32,
    pub runlist_id: NvU32,
    /// PHYSICAL address of this submit's fence semaphore (in the channel's
    /// sysmem buffer). Set once the submit reaches the doorbell. For the async
    /// path ([`exec_submit_async`]) this is how the caller polls the fence
    /// WITHOUT holding the RM gate: `phys_to_virt(fence_sem_phys)` reads the
    /// same u32 the RM's own inline poll would.
    pub fence_sem_phys: u64,
}

extern "C" {
    fn eclipse_rm_exec_submit_signaled(
        device_instance: NvU32,
        ctx_idx: NvU32,
        push_va: u64,
        push_len_bytes: NvU32,
        fence_payload: NvU32,
        timeout_ms: NvU32,
        out: *mut ExecSignal,
    ) -> NV_STATUS;
}

/// Like [`exec_submit`], but appends a second, kernel-authored GP entry
/// (a single host semaphore RELEASE writing `fence_payload` to a fixed
/// scratch offset in the channel's OWN buffer -- never the caller's) right
/// after the caller's pushbuffer, then polls it for up to `timeout_ms`.
/// Backs the nouveau-uAPI `EXEC` ioctl's `sig_count == 1` path -- see that
/// function's doc for exactly what a landed fence does and does not prove
/// (HOST/PBDMA fetch, not necessarily compute-engine completion).
pub fn exec_submit_signaled(
    device_instance: u32,
    ctx_idx: u32,
    push_va: u64,
    push_len_bytes: u32,
    fence_payload: u32,
    timeout_ms: u32,
) -> Result<ExecSignal, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut out = ExecSignal {
        lookup_status: 0xFFFF_FFFF,
        map_status: 0xFFFF_FFFF,
        token_status: 0xFFFF_FFFF,
        submit_status: 0xFFFF_FFFF,
        fence_submit_status: 0xFFFF_FFFF,
        fence_wait_status: 0xFFFF_FFFF,
        fence_value: 0,
        work_token: 0,
        runlist_id: 0,
        fence_sem_phys: 0,
    };
    let status = unsafe {
        eclipse_rm_exec_submit_signaled(
            device_instance,
            ctx_idx,
            push_va,
            push_len_bytes,
            fence_payload,
            timeout_ms,
            &mut out,
        )
    };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

/// Like [`exec_submit_signaled`] but ASYNC: submits the caller's pushbuffer plus
/// the kernel fence GP entry and rings the doorbell, then returns IMMEDIATELY
/// (`timeout_ms = 0` tells the C side not to poll). The `RmGate` is held only for
/// the submit -- microseconds -- and released the instant this returns; the
/// caller then polls `out.fence_sem_phys` via `phys_to_virt` on its own, WITHOUT
/// the gate.
///
/// This is the whole point of the split: the old path held the gate (a spinlock)
/// across the full up-to-1 s fence poll, so every other thread -- the compositor
/// included -- busy-waited behind it; a hung client wedged the desktop. Now a
/// slow or hung fence spins only the client's OWN thread, which is preemptible,
/// and never the RM gate. Safe against the RPC/VMAR/TLB-shootdown deadlocks the
/// gate guards: only ONE thread is ever inside the RM (the async poll is a plain
/// CPU read of a sysmem semaphore, not an RM entry).
///
/// `out.fence_wait_status` is NOT set here (no poll happened) -- the caller sets
/// it from its own poll of `fence_sem_phys`.
pub fn exec_submit_async(
    device_instance: u32,
    ctx_idx: u32,
    push_va: u64,
    push_len_bytes: u32,
    fence_payload: u32,
) -> Result<ExecSignal, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut out = ExecSignal {
        lookup_status: 0xFFFF_FFFF,
        map_status: 0xFFFF_FFFF,
        token_status: 0xFFFF_FFFF,
        submit_status: 0xFFFF_FFFF,
        fence_submit_status: 0xFFFF_FFFF,
        fence_wait_status: 0xFFFF_FFFF,
        fence_value: 0,
        work_token: 0,
        runlist_id: 0,
        fence_sem_phys: 0,
    };
    // timeout_ms = 0 => submit only, do not poll (see the C function).
    let status = unsafe {
        eclipse_rm_exec_submit_signaled(
            device_instance,
            ctx_idx,
            push_va,
            push_len_bytes,
            fence_payload,
            0,
            &mut out,
        )
    };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

// ---------------------------------------------------------------------
// Direct-submit fast path (nouveau-uAPI EXEC without an RM entry per
// submission). See `eclipse_rm_exec_fast_prepare`'s doc in
// vendor/eclipse_rm_init.c: the RM computes the per-channel CONSTANTS once
// (work-submit token, a persistent BAR1 mapping of the vidmem USERD, the
// physical pages of the ring/fence scratch, the doorbell register) and the
// driver then performs each submit itself -- GP entries, GPPut, doorbell --
// exactly the three things real nouveau does per submit.
// ---------------------------------------------------------------------

/// Mirror of `EclipseExecFast` (vendor/eclipse_rm_init.c). Field order and
/// widths are the ABI; keep both sides identical.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ExecFast {
    pub status: NvU32,
    pub work_token: NvU32,
    pub runlist_id: NvU32,
    pub userd_size: NvU32,
    pub userd_cpu: u64,
    pub fence_pb_phys: u64,
    pub fence_sem_phys: u64,
    pub gpfifo_phys: u64,
    pub buf_gpu_va: u64,
    pub gpfifo_entries: NvU32,
    pub doorbell_reg: NvU32,
    pub fence_pb_off: NvU32,
    pub fence_sem_off: NvU32,
    pub gpfifo_off: NvU32,
    pub slot_bytes: NvU32,
    pub chk_gp_entry0: NvU32,
    pub chk_gp_entry1: NvU32,
    pub chk_sem_hdr: NvU32,
    pub chk_sem_addr_hi: NvU32,
    pub chk_sem_execute: NvU32,
    pub userd_gpget_off: NvU32,
    pub userd_gpput_off: NvU32,
}

/// The push VA / length the C side encodes into `chk_gp_entry0/1` and
/// `chk_sem_addr_hi`, so the Rust encoder can be checked against the SDK's
/// DRF macros at prepare time (`ECLIPSE_FAST_CHK_VA` / `_LEN` in C).
pub const EXEC_FAST_CHK_VA: u64 = 0x0000_00A5_0001_23F0;
pub const EXEC_FAST_CHK_LEN: u32 = 0x1F0;

extern "C" {
    fn eclipse_rm_exec_fast_prepare(
        gpu_instance: NvU32,
        ctx_idx: NvU32,
        out: *mut ExecFast,
    ) -> NV_STATUS;
    fn eclipse_rm_exec_fast_release(gpu_instance: NvU32, ctx_idx: NvU32) -> NV_STATUS;
}

/// Compute (and map) the per-channel constants of context `ctx_idx` for the
/// direct-submit path. Idempotent: a second call reuses the USERD mapping.
/// `Err(status)` when the RM call itself failed; `Ok(f)` with `f.status !=
/// NV_OK` when a stage inside failed (the C trace names it).
pub fn exec_fast_prepare(device_instance: u32, ctx_idx: u32) -> Result<ExecFast, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut out = ExecFast::default();
    let status = unsafe { eclipse_rm_exec_fast_prepare(device_instance, ctx_idx, &mut out) };
    if status == NV_OK {
        Ok(out)
    } else {
        Err(status)
    }
}

/// Drop the persistent USERD mapping of `ctx_idx`. Call BEFORE [`ctx_free`],
/// and only once no direct submit can still be touching the window.
pub fn exec_fast_release(device_instance: u32, ctx_idx: u32) -> NV_STATUS {
    let _gate = RmGate::lock();
    unsafe { eclipse_rm_exec_fast_release(device_instance, ctx_idx) }
}

extern "C" {
    fn eclipse_rm_map_peer_fence(
        gpu_instance: NvU32,
        consumer_ctx: NvU32,
        producer_ctx: NvU32,
        producer_fence_gpu_va: NvU64,
        p_consumer_va: *mut NvU64,
    ) -> NV_STATUS;
    fn eclipse_rm_gem_fbmem_offset(
        gpu_instance: NvU32,
        ctx_idx: NvU32,
        h_memory: NvU32,
        p_offset: *mut NvU64,
    ) -> NV_STATUS;
    fn eclipse_rm_comptag_caps(gpu_instance: NvU32, p_out: *mut RmComptagCaps) -> NV_STATUS;
}

/// What the GPU reports about comptags, field for field `EclipseRmComptagCaps`
/// in `eclipse_rm_init.c`. Every field is 0 or 1 except `compr_page_shift`.
///
/// This is reported rather than reduced to a verdict on purpose: there are
/// THREE comptag modes, not two. One-to-one and raw are the ones in which the
/// line is derived from the physical address, and the RM's own asserts accept
/// only those; one-to-four exists and is neither. So a caller that sees
/// `one_to_four` must refuse rather than fall through to "not one-to-one,
/// therefore raw", and `/proc` can say which mode a board is actually in.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RmComptagCaps {
    pub one_to_one: u32,
    pub one_to_four: u32,
    pub raw_mode: u32,
    pub compbit_backing_off: u32,
    pub post_l2_off: u32,
    pub scrub_on_free: u32,
    pub vas_for_ce: u32,
    pub compr_page_shift: u32,
}

/// Map a producer fence semaphore into the consumer VAS for HW ACQUIRE.
/// Same-ctx returns the producer VA unchanged. Cross-ctx maps the producer's
/// channel sysmem (`hPhysBuf`) into the consumer VAS (cached until either
/// context is freed). Returns `None` only on RM failure (caller falls back
/// to a CPU wait).
pub fn map_peer_fence_sem(
    device_instance: u32,
    consumer_ctx: u32,
    producer_ctx: u32,
    producer_fence_gpu_va: u64,
) -> Option<u64> {
    let _gate = RmGate::lock();
    let mut consumer_va: NvU64 = 0;
    let status = unsafe {
        eclipse_rm_map_peer_fence(
            device_instance,
            consumer_ctx,
            producer_ctx,
            producer_fence_gpu_va,
            &mut consumer_va,
        )
    };
    if status == NV_OK && consumer_va != 0 {
        Some(consumer_va)
    } else {
        None
    }
}

/// The GPU's comptag configuration, read from `kmemsysGetStaticConfig` and the
/// memory manager. Read-only: allocates nothing and changes no state.
pub fn comptag_caps(device_instance: u32) -> Result<RmComptagCaps, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut caps = RmComptagCaps::default();
    let status = unsafe { eclipse_rm_comptag_caps(device_instance, &mut caps) };
    if status == NV_OK {
        Ok(caps)
    } else {
        Err(status)
    }
}

/// FBMEM (VRAM) offset of a GEM object via `memdescGetPhysAddr(..., AT_GPU, 0)`.
/// Only meaningful for `NV01_MEMORY_LOCAL_USER` allocations.
pub fn gem_fbmem_offset(
    device_instance: u32,
    ctx_idx: u32,
    h_memory: u32,
) -> Result<u64, NV_STATUS> {
    let _gate = RmGate::lock();
    let mut offset: NvU64 = 0;
    let status =
        unsafe { eclipse_rm_gem_fbmem_offset(device_instance, ctx_idx, h_memory, &mut offset) };
    if status == NV_OK {
        Ok(offset)
    } else {
        Err(status)
    }
}

#[cfg(test)]
mod rm_gate_tests {
    use super::*;
    extern crate std;
    use core::sync::atomic::Ordering;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    /// Everything here reads and writes one process-global flag, and `cargo
    /// test` runs test functions in parallel: a second test taking the gate
    /// while this one holds it would be a race, not a test. So the gate gets
    /// exactly one test, and it hands the flag back free.
    ///
    /// What it is guarding is the freeze this gate was added for: the RM's own
    /// contended lock path has never run in this port, so two ioctls entering
    /// the RM at once drove it into untested blocking code and the machine
    /// froze at boot with a dead console.
    #[test]
    fn the_rm_gate_lets_exactly_one_caller_in_and_always_hands_it_back() {
        let _turnstile = gate_test_turnstile();
        assert!(
            !RM_CALL_GATE.load(Ordering::SeqCst),
            "the gate was already held before this test: something leaked it"
        );

        // Taking it marks it held, and dropping it hands it back. A gate that
        // is not released leaves every later RM entry spinning forever.
        {
            let _gate = RmGate::lock();
            assert!(
                RM_CALL_GATE.load(Ordering::SeqCst),
                "the gate was not taken"
            );
        }
        assert!(
            !RM_CALL_GATE.load(Ordering::SeqCst),
            "dropping the guard must hand the gate back"
        );

        // A path that returns early from the middle of the critical section
        // still releases it: the release is a `Drop`, not a line at the end.
        fn returns_early() -> u32 {
            let _gate = RmGate::lock();
            if RM_CALL_GATE.load(Ordering::SeqCst) {
                return 1;
            }
            0
        }
        assert_eq!(returns_early(), 1);
        assert!(
            !RM_CALL_GATE.load(Ordering::SeqCst),
            "an early return left the RM gated"
        );

        // And so does a panic inside it. In the kernel this is the page fault
        // or assertion that fires inside a critical section: without the
        // release on the way out, the panic stops being a panic and becomes a
        // deadlock, with every other thread spinning on a gate nobody holds.
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let _gate = RmGate::lock();
            panic!("an assertion inside the RM");
        }));
        assert!(panicked.is_err());
        assert!(
            !RM_CALL_GATE.load(Ordering::SeqCst),
            "a panic inside the critical section left the RM gated for good"
        );

        // The exclusion itself: a second caller waits for the first to leave,
        // which is the whole purpose -- it must wait HERE, in our spin, and
        // not be let into the RM alongside it.
        let (reached_tx, reached_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (got_tx, got_rx) = mpsc::channel();
        let holder = thread::spawn(move || {
            let _gate = RmGate::lock();
            reached_tx.send(()).unwrap();
            // Hold it until the main thread says it has been waiting.
            release_rx.recv().unwrap();
        });
        reached_rx.recv_timeout(Duration::from_secs(10)).unwrap();

        let waiter = thread::spawn(move || {
            let _gate = RmGate::lock();
            got_tx.send(Instant::now()).unwrap();
        });
        // While the first holds it, the second must not get in.
        assert!(
            got_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "two callers were inside the RM at once"
        );
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        // And once it is free, the waiter gets in without being woken by
        // anything: the spin is its own progress.
        got_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the waiter never got the gate after it was released");
        waiter.join().unwrap();

        assert!(
            !RM_CALL_GATE.load(Ordering::SeqCst),
            "the gate was left held at the end of the test"
        );
    }
}

#[cfg(test)]
mod ce_path_tests {
    use super::*;
    use core::sync::atomic::Ordering;

    /// The present path as the compositor drives it: every entry into the RM
    /// under the gate, the looks at the copy included, and the gate open
    /// between them.
    ///
    /// Both halves cost a debugging. Holding the gate across a CE wait -- up to
    /// 100 ms -- starved TLB shootdowns and blocked NVK's `GEM_NEW` on another
    /// thread. Waiting without it put two threads in the RM at once, and the
    /// RM freed the same block twice. A gate kept between looks hangs here:
    /// the next look takes it again.
    #[test]
    fn the_present_path_enters_the_rm_under_the_gate_and_waits_outside_it() {
        let _turnstile = gate_test_turnstile();
        ce_rm::arm(NV_OK, NV_OK, NV_OK, 0x1234);
        ce_rm::takes(3);

        assert_eq!(ce_blit(0, 0x10_0000, 0xBEEF_0000, 0x4000), NV_OK);

        let calls = ce_rm::calls();
        assert_eq!(
            calls.iter().map(|c| c.what).collect::<alloc::vec::Vec<_>>(),
            alloc::vec!["blit", "poll", "poll", "poll", "poll", "release"]
        );
        for call in &calls {
            assert!(call.gate_held, "{} entered the RM ungated", call.what);
        }
        assert!(
            !RM_CALL_GATE.load(Ordering::SeqCst),
            "the present path left the RM gated"
        );
    }

    /// Every asynchronous entry point has that same shape, not just the one
    /// the test above happens to call.
    #[test]
    fn every_async_ce_entry_point_has_the_same_gate_discipline() {
        let _turnstile = gate_test_turnstile();
        let cases: alloc::vec::Vec<(&str, &dyn Fn() -> NV_STATUS)> = alloc::vec![
            (
                "ce_blit",
                &(|| ce_blit(0, 0x1000, 0x2000, 0x40)) as &dyn Fn() -> NV_STATUS
            ),
            ("ce_blit_p2p", &(|| ce_blit_p2p(0, 0x1000, 0x2000, 0x40))),
            (
                "ce_blit_p2p_2d",
                &(|| ce_blit_p2p_2d(0, 0x1000, 256, 0x2000, 256, 256, 4)),
            ),
        ];
        for (name, call) in cases {
            ce_rm::arm(NV_OK, NV_OK, NV_OK, 7);
            assert_eq!(call(), NV_OK, "{}", name);
            let calls = ce_rm::calls();
            assert_eq!(calls.len(), 3, "{} did not submit, look and release", name);
            assert_eq!(calls[1].what, "poll", "{}", name);
            for one in &calls {
                assert!(one.gate_held, "{}: {} outside the gate", name, one.what);
            }
        }
    }

    /// The synchronous memsets have no wait to leave outside: they are one RM
    /// entry, entirely under the gate, and must not invent a wait or a release
    /// for work that was never submitted asynchronously.
    #[test]
    fn the_memset_entry_points_are_one_gated_call_and_never_wait() {
        let _turnstile = gate_test_turnstile();
        let cases: alloc::vec::Vec<(&str, &dyn Fn() -> NV_STATUS)> = alloc::vec![
            (
                "fill_fb",
                &(|| ce_fill_fb(0, 0x10_0000, 0x4000, 0xFF)) as &dyn Fn() -> NV_STATUS
            ),
            (
                "fill_fb_p2p",
                &(|| ce_fill_fb_p2p(0, 0xC000_0000, 0x4000, 0x00)),
            ),
        ];
        for (name, call) in cases {
            ce_rm::arm(NV_OK, NV_OK, NV_OK, 0);
            assert_eq!(call(), NV_OK, "{}", name);
            let calls = ce_rm::calls();
            assert_eq!(
                calls.len(),
                1,
                "{} made {} calls into the RM, not one",
                name,
                calls.len()
            );
            assert_eq!(calls[0].what, name);
            assert!(calls[0].gate_held, "{} ran outside the gate", name);
        }
    }

    // -----------------------------------------------------------------
    // Which of the three statuses the caller sees. `CE_PRESENT_WEDGED` in the
    // display driver latches off on any non-NV_OK return, so a status that
    // gets lost here is a present path that stays wedged -- or one that keeps
    // presenting over a GPU that never finished the copy.
    // -----------------------------------------------------------------

    /// A submit that failed has no work in flight: waiting on it would block
    /// on a work id the RM never issued, and releasing would free memdescs
    /// that were never stashed.
    #[test]
    fn a_failed_submit_is_returned_without_waiting_or_releasing() {
        let _turnstile = gate_test_turnstile();
        ce_rm::arm(NV_ERR_INSUFFICIENT_RESOURCES, NV_OK, NV_OK, 99);

        assert_eq!(
            ce_blit(0, 0x1000, 0x2000, 0x40),
            NV_ERR_INSUFFICIENT_RESOURCES
        );
        assert_eq!(ce_rm::sequence(), alloc::vec!["blit"]);
    }

    /// A wait that timed out is what the caller has to see -- that is the
    /// wedged GPU -- but the stashed memdescs still have to be freed, or every
    /// timed-out present leaks them.
    #[test]
    fn a_failed_wait_is_returned_and_the_release_still_runs() {
        let _turnstile = gate_test_turnstile();
        ce_rm::arm(NV_OK, NV_ERR_TIMEOUT, NV_OK, 5);

        assert_eq!(ce_blit(0, 0x1000, 0x2000, 0x40), NV_ERR_TIMEOUT);
        assert_eq!(ce_rm::sequence(), alloc::vec!["blit", "poll", "release"]);
    }

    /// A copy that never ends is given up on, and what it stashed is freed.
    #[test]
    fn a_copy_that_never_ends_times_out() {
        let _turnstile = gate_test_turnstile();
        ce_rm::arm(NV_OK, NV_OK, NV_OK, 5);
        ce_rm::takes(u64::MAX);

        assert_eq!(ce_blit(0, 0x1000, 0x2000, 0x40), NV_ERR_TIMEOUT);
        let calls = ce_rm::sequence();
        assert!(calls.len() > 3, "gave up after {} calls", calls.len());
        assert_eq!(calls.last(), Some(&"release"));
    }

    /// With a clean wait, a failing release is the only bad news there is, so
    /// it must not be swallowed.
    #[test]
    fn a_failed_release_surfaces_when_the_wait_was_clean() {
        let _turnstile = gate_test_turnstile();
        ce_rm::arm(NV_OK, NV_OK, NV_ERR_INVALID_STATE, 5);

        assert_eq!(ce_blit(0, 0x1000, 0x2000, 0x40), NV_ERR_INVALID_STATE);
    }

    /// And when both fail, the wait wins: it names what actually went wrong
    /// with the copy, while the release failure is downstream of it.
    #[test]
    fn the_wait_outranks_the_release_when_both_fail() {
        let _turnstile = gate_test_turnstile();
        ce_rm::arm(NV_OK, NV_ERR_TIMEOUT, NV_ERR_INVALID_STATE, 5);

        assert_eq!(ce_blit(0, 0x1000, 0x2000, 0x40), NV_ERR_TIMEOUT);
    }

    // -----------------------------------------------------------------
    // What reaches the RM.
    // -----------------------------------------------------------------

    /// The wait has to be about the work the submit just handed back. A
    /// dropped work id waits on 0 -- some other, older copy -- and reports
    /// success for a present that never landed.
    #[test]
    fn the_wait_asks_about_the_work_id_the_submit_handed_back() {
        let _turnstile = gate_test_turnstile();
        ce_rm::arm(NV_OK, NV_OK, NV_OK, 0xDEAD_BEEF);

        assert_eq!(ce_blit(3, 0x1000, 0x2000, 0x40), NV_OK);
        let calls = ce_rm::calls();
        assert_eq!(
            calls[1].args,
            alloc::vec![3, 0xDEAD_BEEF],
            "the wait must name this GPU and this work id"
        );
    }

    /// The 2D P2P blit takes seven numbers, four of them interchangeable at
    /// the type level (`dst_pitch`, `src_pitch`, `row_bytes`, `line_count` are
    /// all `u32`), so a swapped pair compiles and silently tears the image.
    /// This pins the order they reach the RM in.
    #[test]
    fn the_2d_p2p_blit_passes_its_seven_numbers_in_order() {
        let _turnstile = gate_test_turnstile();
        ce_rm::arm(NV_OK, NV_OK, NV_OK, 1);

        assert_eq!(
            ce_blit_p2p_2d(2, 0xC000_0000, 0x1D00, 0x8000_0000, 0x1E00, 0x1C00, 0x438),
            NV_OK
        );
        let calls = ce_rm::calls();
        assert_eq!(
            calls[0].args,
            alloc::vec![2, 0xC000_0000, 0x1D00, 0x8000_0000, 0x1E00, 0x1C00, 0x438]
        );
    }

    /// The plain blit's four, same reason: destination offset and source
    /// address are both `u64`, and swapping them writes the framebuffer's
    /// contents into the compositor's buffer instead of the other way round.
    #[test]
    fn the_plain_blit_passes_its_four_numbers_in_order() {
        let _turnstile = gate_test_turnstile();
        ce_rm::arm(NV_OK, NV_OK, NV_OK, 1);

        assert_eq!(ce_blit(1, 0x10_0000, 0xBEEF_0000, 0x3F_C000), NV_OK);
        assert_eq!(
            ce_rm::calls()[0].args,
            alloc::vec![1, 0x10_0000, 0xBEEF_0000, 0x3F_C000]
        );
    }
}

#[cfg(test)]
mod bar1_fault_tests {
    use super::*;

    fn quiet() -> Bar1Fault {
        Bar1Fault {
            bar1_block: 0x801f_74c0,
            rebind_status: NO_REBIND,
            bind_status_after: NO_REBIND,
            bar1_word_after: NO_REBIND,
            flags: BAR1_CONSOLE_REQUESTED | BAR1_CONSOLE_MAPPED | BAR1_PROBED,
            bar1_word: 0x0012_3456,
            vram_word: 0x0012_3456,
            ..Default::default()
        }
    }

    #[test]
    fn a_bar1_that_reads_vram_was_not_rebound_and_is_healthy() {
        let q = quiet();
        assert!(!q.faulted());
        assert!(q.healthy());
        let line = q.describe("gpustep9");
        assert!(
            line.starts_with("[gpustep9] BAR1: BAR1_BLOCK 0x801f74c0 (virtual)"),
            "{}",
            line
        );
        assert!(line.contains("consola en BAR1 0: mapeada"), "{}", line);
        assert!(line.ends_with("(coinciden)"), "{}", line);
        assert!(!line.contains("fallo de MMU"), "{}", line);
    }

    #[test]
    fn the_line_says_when_the_rm_did_not_map_the_console() {
        let q = Bar1Fault {
            flags: BAR1_CONSOLE_REQUESTED,
            ..quiet()
        };
        let line = q.describe("x");
        assert!(line.contains("pedida pero el RM no la mapeo"), "{}", line);
        assert!(!line.contains("PRAMIN"), "unprobed: {}", line);
        assert!(q.healthy(), "nothing read, nothing to blame");
        let none = Bar1Fault {
            flags: 0,
            ..quiet()
        };
        assert!(none.describe("x").contains("no pedida"));
    }

    #[test]
    fn a_bar1_reading_other_memory_is_not_healthy() {
        let q = Bar1Fault {
            bar1_word: 0,
            ..quiet()
        };
        assert!(!q.healthy());
        assert!(q.describe("x").contains("BAR1 no llega a la VRAM"));
    }

    #[test]
    fn a_found_fault_names_the_address_the_bind_and_the_rebind() {
        let fault = Bar1Fault {
            status: 0x8000_0001,
            addr_lo: 0x0008_0000,
            inst_lo: 0xf74c_0080,
            info: 0x0011_0802,
            rebind_status: NV_OK,
            bind_status: 0x3,
            bind_status_after: 0,
            bar1_word: 0xbad0_acf4,
            bar1_word_after: 0x0012_3456,
            ..quiet()
        };
        assert!(fault.faulted());
        assert!(!fault.healthy());
        let line = fault.describe("gpustep9");
        assert!(line.contains("BIND_STATUS 0x3;"), "{}", line);
        assert!(line.contains("(BAR1 en fallo)"), "{}", line);
        assert!(line.contains("direccion 0x80000"), "{}", line);
        assert!(
            line.contains("; BAR1 rebindeada, BIND_STATUS despues 0x0"),
            "{}",
            line
        );
        assert!(line.ends_with("(recuperada)"), "{}", line);

        let failed = Bar1Fault {
            rebind_status: 0x65,
            bind_status_after: 0x2,
            bar1_word_after: 0xbad0_acf4,
            ..fault
        };
        let line = failed.describe("x");
        assert!(
            line.contains("el rebind de BAR1 fallo, NV_STATUS=0x65"),
            "{}",
            line
        );
        assert!(line.contains("BIND_STATUS despues 0x2"), "{}", line);
        assert!(line.ends_with("(sigue sin llegar a la VRAM)"), "{}", line);
    }

    #[test]
    fn the_pri_error_sentinel_is_recognised() {
        assert!(pri_error(0xbad0_ac00));
        assert!(pri_error(0xbad0_acf4));
        assert!(!pri_error(0xbad0_ad00));
        assert!(!pri_error(0));
    }
}
