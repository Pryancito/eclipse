//! Only UEFI Display currently.

// The NVIDIA GPU driver is built on the x86_64-only `nvidia-rm-sys` shim
// (which compiles C objects and links the RM blob for that target), so the
// whole stack is gated to x86_64. Other arches get UEFI display only.
// Pure decoding of the 128 bytes a monitor reports about itself. No hardware
// and no arch gate: it is the one part of the display stack that can be run
// and tested without a GPU, which matters because QEMU sends no EDID at all,
// so every caller of this is dead in a VM and live on a real machine.
pub mod edid;

// `resolution=WxH` from rboot.conf, made the connector's preferred mode.
mod requested_mode;
pub use requested_mode::{prefer_requested, requested_mode, set_requested_mode};

#[cfg(target_arch = "x86_64")]
pub mod boot_display;
#[cfg(target_arch = "x86_64")]
pub mod driver_flags;
#[cfg(target_arch = "x86_64")]
mod nouveau_uapi;
#[cfg(target_arch = "x86_64")]
mod nvidia;
#[cfg(target_arch = "x86_64")]
mod nvidia_hooks;
mod uefi;
// A framebuffer lent to a GPU's driver in userspace.
mod lent;
pub use lent::{Flush as LentFlush, LentDisplay};

/// The driver's own name for a private-range DRM ioctl NR, so the kernel's
/// crash-time ioctl trail (`linux_object::fs::devfs::drm_trail`) can print
/// `EXEC` where it would otherwise print `0x52`.
#[cfg(target_arch = "x86_64")]
pub use nouveau_uapi::nouveau_ioctl_name;
#[cfg(target_arch = "x86_64")]
pub use nouveau_uapi::{
    compositor_ctx0, console_gsp_enabled, exec_fast_enabled, gpu_trace_enabled, hwflip_enabled,
    needs_rm_attached, set_compositor_ctx0, set_console_gsp_enabled, set_exec_fast_enabled,
    set_gpu_trace_enabled, set_hwflip_enabled, set_scanout_gpu_bringup, set_surfaceflip_enabled,
    surfaceflip_enabled,
};
/// How long a blocking `GEM_CPU_PREP` waits before it answers EBUSY: 30 s,
/// Linux's `nouveau_gem_ioctl_cpu_prep`, which waits
/// `dma_resv_wait_timeout(.., no_wait ? 0 : 30 * HZ)` and answers -EBUSY
/// when that runs out. One number for the driver's two waits and for the
/// async pre-wait in `linux-object`, which must never outlast them. It was
/// 10 s, in three copies: a job that legitimately took 10-30 s (a long
/// compute or copy, a first shader compile behind a slow GSP) came back to
/// Mesa as a failed map.
pub const CPU_PREP_TIMEOUT_US: u64 = 30_000_000;

/// `GEM_CPU_PREP`'s recogniser and request reader, for the async pre-wait in
/// `linux-object`: that ioctl blocks, and `INode::io_control` is synchronous,
/// so without a sleep ahead of it the sync arm can only spin a core.
#[cfg(target_arch = "x86_64")]
pub use nouveau_uapi::{
    cpu_prep_is_nowait, cpu_prep_request, is_cpu_prep_ioctl, CPU_PREP_REQUEST_BYTES,
};
#[cfg(target_arch = "x86_64")]
pub use nouveau_uapi::{enabled as nouveau_uapi_enabled, set_enabled as set_nouveau_uapi_enabled};
/// `EXEC`'s recogniser and wait-list reader, for the same kind of pre-wait:
/// the waits the GPU cannot take as an ACQUIRE are waited for on the CPU.
#[cfg(target_arch = "x86_64")]
pub use nouveau_uapi::{
    exec_sig_entries, exec_sig_list, exec_wait_list, exec_waits, is_exec_ioctl, EXEC_MAX_WAITS,
    EXEC_REQUEST_BYTES, EXEC_SYNC_BYTES,
};
/// `nvidia.nouveau_uapi` asked for at boot, for a card served later.
#[cfg(target_arch = "x86_64")]
pub use nouveau_uapi::{
    requested as nouveau_uapi_requested, set_requested as set_nouveau_uapi_requested,
};
/// Honouring a compressed PTE kind at `VM_BIND` (`nvidia.gem_comptags`),
/// reached from `zCore`'s cmdline parsing by way of `kernel_hal::drivers`.
#[cfg(target_arch = "x86_64")]
pub use nvidia::comptags::set_enabled as set_gem_comptags_enabled;
/// Fences signalled by the GPU's nonstall interrupt (`nvidia.fence_irq`,
/// ON by default; `=off` polls as before). See `nvidia/fence_irq.rs`.
#[cfg(target_arch = "x86_64")]
pub use nvidia::fence_irq::set_enabled as set_fence_irq_enabled;
/// A GPU context per DRM file (`nvidia.ctx_per_file`, and `nvidia.wlr_vulkan`),
/// reached from `zCore`'s cmdline parsing by way of `kernel_hal::drivers`.
#[cfg(target_arch = "x86_64")]
pub use nvidia::file_ctx::set_enabled as set_ctx_per_file_enabled;
/// The GPU side of `/dev/nvidiactl` and `/dev/nvidia<N>`
/// (`nvidia.nvidiactl`), for the device nodes in `linux-object`.
#[cfg(target_arch = "x86_64")]
pub use nvidia::frontend as nvctl;
/// `udrv-nvidia` frees closed buffers from a thread of its own
/// (`DrmScheme::reap_service`), not inside submits and closes.
#[cfg(target_arch = "x86_64")]
pub use nvidia::gem_free_queue::set_background as set_reaper_thread;
/// The 256 MiB single-object cap only where the memory must be one block
/// (`nvidia.gem_vram_cap`, ON by default), reached from `zCore`'s cmdline
/// parsing by way of `kernel_hal::drivers`.
#[cfg(target_arch = "x86_64")]
pub use nvidia::gem_quota::set_cap_by_placement as set_gem_vram_cap_enabled;
/// The VRAM placement hatch (`nvidia.gem_vram`), reached from `zCore`'s
/// cmdline parsing by way of `kernel_hal::drivers`.
#[cfg(target_arch = "x86_64")]
pub use nvidia::gem_vram::set_enabled as set_gem_vram_enabled;
/// `VRAM | MAPPABLE` gets a CPU mapping (`nvidia.gem_mappable`, ON by
/// default), reached from `zCore`'s cmdline parsing by way of
/// `kernel_hal::drivers`.
#[cfg(target_arch = "x86_64")]
pub use nvidia::gem_vram::set_mappable_enabled as set_gem_mappable_enabled;
/// A wait on another context's fence as a GPU ACQUIRE
/// (`nvidia.cross_ctx_acquire=on`, OFF by default as on Linux).
#[cfg(target_arch = "x86_64")]
pub use nvidia::implicit_sync::set_cross_ctx_acquire;
/// A `VM_BIND` the RM refuses part-way puts back what its earlier ops
/// changed (`nvidia.vm_bind_unwind`, ON by default). See
/// `nvidia/vm_bind.rs`.
#[cfg(target_arch = "x86_64")]
pub use nvidia::vm_bind::set_unwind_enabled as set_vm_bind_unwind_enabled;
/// `nvidia.registry=`: the RM's registry keys, `NVreg_RegistryDwords` of
/// Linux, for `zCore`'s cmdline parsing by way of `kernel_hal::drivers`.
/// Must run before the RM comes up. The keys taken.
#[cfg(target_arch = "x86_64")]
pub fn set_nvidia_registry(text: &str) -> alloc::vec::Vec<(alloc::string::String, u32)> {
    nvidia_rm_sys::registry::set(text)
}
/// The implicit-sync switch (`nvidia.implicit_sync=on`, default off), for `zCore`'s
/// cmdline parsing by way of `kernel_hal::drivers`.
#[cfg(target_arch = "x86_64")]
pub use nvidia::implicit_sync::{
    enabled as implicit_sync_enabled, set_enabled as set_implicit_sync_enabled,
};
/// Real `GEM_PUSHBUF` submission for the classic nvc0 OpenGL driver
/// (`nvidia.gem_pushbuf`), reached from `zCore`'s cmdline parsing by way of
/// `kernel_hal::drivers`.
#[cfg(target_arch = "x86_64")]
pub use nvidia::pushbuf::set_enabled as set_gem_pushbuf_enabled;
/// `nvidia.nvkms` was asked for, so every NVIDIA card's display is nvkms's,
/// reached from `zCore`'s cmdline parsing by way of `kernel_hal::drivers`.
#[cfg(target_arch = "x86_64")]
pub use nvidia::set_nvkms_requested;
#[cfg(target_arch = "x86_64")]
pub use nvidia::{
    boot_edid, boot_fb_info, hdmi_audio_status, nvidia_hda_is_monitor_gpu, set_boot_edid,
    set_boot_fb_info, NvidiaGpu, NvidiaGpuDriverPci,
};

/// Re-export of `nvidia_rm_sys::os_interface::set_thread_id_provider`, so
/// `zCore` (which depends on this crate via kernel-hal, not on nvidia-rm-sys
/// directly) can hand the RM a REAL per-thread identity at boot -- see the
/// provider's doc in os_interface.rs for the lock-reentrancy bug a constant
/// id causes.
#[cfg(target_arch = "x86_64")]
pub fn set_rm_thread_id_provider(f: fn() -> u64) {
    nvidia_rm_sys::os_interface::set_thread_id_provider(f);
}
/// No RM off x86_64 (`nvidia-rm-sys` is an x86_64-only dependency of this
/// crate, see Cargo.toml), so there is nobody to hand the provider to.
#[cfg(not(target_arch = "x86_64"))]
pub fn set_rm_thread_id_provider(_f: fn() -> u64) {}
pub use uefi::UefiDisplay;

/// Re-push ELD and unmute HDMI/DP audio on the GPU driving the monitor.
/// The HDA driver calls this at stream start: firmware GOP never enables
/// audio packets, so without it `wavplay` succeeds and the monitor stays
/// silent. Matches Linux: one HDMI sink (the live display), not every GPU.
pub fn kick_hdmi_audio() {
    #[cfg(target_arch = "x86_64")]
    nvidia::NvidiaGpu::kick_hdmi_audio_all();
}

/// How many times a driver of the monitor's GPU has turned up since boot:
/// a process that starts to serve the GPUs' RM counts one. The HDA driver
/// kicks HDMI/DP audio again when this moves under a running stream, whose
/// first kick (at its start) found nobody to tell.
static DISPLAY_DRIVERS_ARRIVED: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// A driver of the monitor's GPU turned up ([`display_drivers_arrived`]).
pub fn note_display_driver_arrived() {
    DISPLAY_DRIVERS_ARRIVED.fetch_add(1, core::sync::atomic::Ordering::AcqRel);
}

/// See [`DISPLAY_DRIVERS_ARRIVED`].
pub fn display_drivers_arrived() -> u64 {
    DISPLAY_DRIVERS_ARRIVED.load(core::sync::atomic::Ordering::Acquire)
}

/// Whether this NVIDIA HDA function (`bus:dev.1`) belongs to the GPU that
/// scans out the GOP framebuffer. Extra GPUs are left unbound, like Linux
/// leaving their HDMI pins without ELD. Always `true` off x86_64 (no NVIDIA
/// driver).
#[cfg(not(target_arch = "x86_64"))]
pub fn nvidia_hda_is_monitor_gpu(_bus: u8, _device: u8) -> bool {
    true
}

/// The UEFI-captured EDID is only wired up on x86_64 (via the NVIDIA/UEFI
/// boot path). On other arches there is no boot EDID; readers (procfs
/// `gpuedid`, the DRM synthetic connector) get `None` and fall back to their
/// mode-derived estimates.
#[cfg(not(target_arch = "x86_64"))]
pub fn boot_edid() -> Option<([u8; 128], u32)> {
    None
}

/// The nouveau-compatible uAPI (and the syncobj capability bits gated on it)
/// only exists on x86_64, where the NVIDIA driver itself exists. Other
/// arches never enable it.
#[cfg(not(target_arch = "x86_64"))]
pub fn nouveau_uapi_enabled() -> bool {
    false
}

/// No nouveau uAPI off x86_64, so no `GEM_CPU_PREP` to wait ahead of.
#[cfg(not(target_arch = "x86_64"))]
pub fn is_cpu_prep_ioctl(_request: u32) -> bool {
    false
}

/// No nouveau uAPI off x86_64, so no `GEM_NEW`/`VM_BIND`/`EXEC` that could
/// ever find the RM cold.
#[cfg(not(target_arch = "x86_64"))]
pub fn needs_rm_attached(_request: u32) -> bool {
    false
}

/// Unreachable off x86_64: no driver-private ioctl is ever recognised there.
#[cfg(not(target_arch = "x86_64"))]
pub fn nouveau_ioctl_name(_nr: u32) -> &'static str {
    "ioctl"
}

/// Unreachable off x86_64, where nothing recognises the ioctl.
#[cfg(not(target_arch = "x86_64"))]
pub const CPU_PREP_REQUEST_BYTES: usize = 8;

/// Unreachable off x86_64: [`is_cpu_prep_ioctl`] never says yes there.
///
/// # Safety
/// Never called; the signature matches the x86_64 one.
#[cfg(not(target_arch = "x86_64"))]
pub unsafe fn cpu_prep_request(_arg: usize) -> (u32, u32) {
    (0, 0)
}

/// Unreachable off x86_64, and "does not block" is the safe answer anyway.
#[cfg(not(target_arch = "x86_64"))]
pub fn cpu_prep_is_nowait(_flags: u32) -> bool {
    true
}

/// No nouveau uAPI off x86_64, so no `EXEC` to wait ahead of.
#[cfg(not(target_arch = "x86_64"))]
pub fn is_exec_ioctl(_request: u32) -> bool {
    false
}

/// Unreachable off x86_64 ([`is_exec_ioctl`] is false there).
#[cfg(not(target_arch = "x86_64"))]
pub const EXEC_REQUEST_BYTES: usize = 40;

/// Unreachable off x86_64 ([`is_exec_ioctl`] is false there).
#[cfg(not(target_arch = "x86_64"))]
pub const EXEC_SYNC_BYTES: usize = 16;

/// Unreachable off x86_64 ([`is_exec_ioctl`] is false there).
#[cfg(not(target_arch = "x86_64"))]
pub const EXEC_MAX_WAITS: u32 = 256;

/// Unreachable off x86_64 ([`is_exec_ioctl`] is false there).
///
/// # Safety
/// Never called: there is no request to read.
#[cfg(not(target_arch = "x86_64"))]
pub unsafe fn exec_wait_list(_arg: usize) -> (usize, u32) {
    (0, 0)
}

/// Unreachable off x86_64 ([`is_exec_ioctl`] is false there).
///
/// # Safety
/// Never called: there is no request to read.
#[cfg(not(target_arch = "x86_64"))]
pub unsafe fn exec_sig_list(_arg: usize) -> (usize, u32) {
    (0, 0)
}

/// Unreachable off x86_64 ([`is_exec_ioctl`] is false there).
///
/// # Safety
/// Never called: there is no request to read.
#[cfg(not(target_arch = "x86_64"))]
pub unsafe fn exec_sig_entries(
    _sig_ptr: usize,
    _sig_count: u32,
) -> alloc::vec::Vec<(u32, u64, bool)> {
    alloc::vec::Vec::new()
}

/// Unreachable off x86_64 ([`is_exec_ioctl`] is false there).
///
/// # Safety
/// Never called: there is no request to read.
#[cfg(not(target_arch = "x86_64"))]
pub unsafe fn exec_waits(
    _wait_ptr: usize,
    _wait_count: u32,
) -> Option<(alloc::vec::Vec<u32>, alloc::vec::Vec<u64>)> {
    None
}

/// The CE page-flip (`nvidia.hwflip`) and NVC57E surface-flip
/// (`nvidia.surfaceflip`) opt-ins live in the NVIDIA driver, which only
/// exists on x86_64. Off x86_64 there is no hardware flip path at all, so
/// both read `false` and callers stay on the software-KMS blit. Mirrors the
/// `kernel_hal::drivers` wrappers of the same names.
#[cfg(not(target_arch = "x86_64"))]
pub fn hwflip_enabled() -> bool {
    false
}

#[cfg(not(target_arch = "x86_64"))]
pub fn surfaceflip_enabled() -> bool {
    false
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    /// The provider `zCore` installs at boot is what the RM's
    /// `os_get_current_thread` answers with: the re-export reaches
    /// `os_interface`, and the provider's number comes back as the id.
    #[test]
    fn the_thread_id_provider_reaches_the_rm() {
        let _g = crate::test_globals::LOCK.lock();
        super::set_rm_thread_id_provider(|| 0x5150);
        let mut id: u64 = 0;
        assert_eq!(
            nvidia_rm_sys::os_interface::os_get_current_thread(&mut id),
            nvidia_rm_sys::types::NV_OK
        );
        assert_eq!(id, 0x5150);
        // Leave the RM a provider that answers like none was installed.
        super::set_rm_thread_id_provider(|| 0);
    }
}
