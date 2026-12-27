/*
 * OUR code, not NVIDIA's -- the Eclipse-native equivalent of what
 * NVIDIA's real Linux platform layer does around RM bring-up
 * (kernel-open's rm_init_rm entry + arch/nvalloc/unix/src/osinit.c's
 * osRmInitRm / osInitNvMapping / RmInitAdapter), which Eclipse doesn't
 * vendor since it's Linux-specific. Every RM function called from here
 * (tlsInitialize, coreInitializeRm, REGISTER_ALL_HALS,
 * threadStateInitSetupFlags, rmapiLockAcquire/Release,
 * gpumgrAllocGpuInstance, rmGpuLockAlloc, gpumgrCreateDevice,
 * gpumgrAttachGpu, gpuEncodeDomainBusDevice) is real, unmodified NVIDIA
 * code already vendored via build.rs -- this file only sequences the
 * calls and packages Eclipse's own PCI/BAR info into the real
 * GPUATTACHARG struct, the same way osInitNvMapping does from
 * nv_state_t.
 *
 * HISTORY -- the original version of this file hand-rolled init as
 * __nvoc_objCreate_OBJSYS + rmapiInitialize + threadStateInitSetupFlags,
 * which hung real hardware solid on first use: constructing OBJSYS runs
 * portMemAllocNonPaged (and much more) on an nvport runtime that
 * portInitialize() had never set up (uninitialized global-allocator
 * state and tracking locks -- undefined behavior, in practice a wedge
 * with no output), and then called rmapiInitialize a SECOND time (the
 * real sysConstruct_IMPL already calls it internally, system.c). The
 * real, portable, already-vendored entry point that does everything in
 * the right order is coreInitializeRm() (system.c): portInitialize ->
 * NVLOG_INIT -> DBG_INIT -> objCreate(OBJSYS) -> nvAssertInit, with
 * sysConstruct_IMPL itself then running osRmInitRm, RmInitCpuInfo,
 * rmLocksAlloc, threadStateGlobalAlloc, rmapiInitialize and the rest.
 * tlsInitialize() (tls.c, also real+vendored) must run first, exactly
 * like NVIDIA's own kernel-open interface layer does, since the rmapi
 * lock allocates TLS entries.
 *
 * REGISTER_ALL_HALS mystery, RESOLVED: it's a real generated
 * `static NV_INLINE` function in src/nvidia/generated/g_hal_register.h
 * (not a Linux-only macro as previously hypothesized), and TU106's HAL
 * module is the third thing it registers. sysConstruct_IMPL calls the
 * platform hook osRmInitRm() (which Linux implements in osinit.c to run
 * REGISTER_ALL_HALS + threadStateInitSetupFlags); Eclipse's equivalent
 * implementation of that hook lives right here in this file now,
 * replacing the old os_boundary.rs stub that returned NOT_SUPPORTED
 * (which would have failed OBJSYS construction cleanly).
 */
#include "nv_ref.h"         /* NV_CONFIG_PCI_NV_3 / NV_CONFIG_PCI_NV_12 */
#include "gpu_mgr/gpu_mgr.h"
#include "gpu/gpu.h"
#include "core/system.h"
#include "core/locks.h"
#include "rmapi/rmapi.h"
#include "core/thread_state.h"
#include "gpu/gsp/kernel_gsp.h"
#include "gpu/gpu_timeout.h"
#include "ctrl/ctrl2080/ctrl2080gpu.h"
#include "ctrl/ctrl2080/ctrl2080fb.h"
#include "ctrl/ctrl2080/ctrl2080gr.h"
#include "ctrl/ctrl2080/ctrl2080internal.h"
#include "os/os.h"
#include "tls/tls.h"
#include "resserv/rs_server.h"
#include "resserv/rs_client.h"
#include "class/cl0080.h"      /* NV01_DEVICE_0 */
#include "class/cl0073.h"      /* NV04_DISPLAY_COMMON */
#include "ctrl/ctrl0073/ctrl0073system.h"    /* GET_SUPPORTED / GET_CONNECT_STATE */
#include "ctrl/ctrl0073/ctrl0073specific.h"  /* GET_EDID_V2 / SET_OD_PACKET / SET_HDMI_ENABLE */
#include "ctrl/ctrl0073/ctrl0073dfp.h"       /* SET_ELD_AUDIO_CAPS / SET_AUDIO_ENABLE */
#include "ctrl/ctrl0073/ctrl0073dp.h"        /* DP_SET_AUDIO_MUTESTREAM */
#include "kernel/gpu/disp/kern_disp.h" /* GPU_GET_KERNEL_DISPLAY + kdispGet* handles */
#include "class/cl2080.h"      /* NV20_SUBDEVICE_0 */
#include "class/cl2080_notification.h" /* NV2080_ENGINE_TYPE_GRAPHICS */
#include "class/clb0b5sw.h"    /* NVB0B5_ALLOCATION_PARAMETERS (copy classes) */
#include "class/cl90f1.h"      /* FERMI_VASPACE_A */
#include "class/cla06c.h"      /* KEPLER_CHANNEL_GROUP_A */
#include "class/cl9067.h"      /* FERMI_CONTEXT_SHARE_A */
#include "class/cl003e.h"      /* NV01_MEMORY_SYSTEM */
#include "class/cl0040.h"      /* NV01_MEMORY_LOCAL_USER */
#include "class/cl50a0.h"      /* NV50_MEMORY_VIRTUAL */
#include "class/clc5c0.h"      /* TURING_COMPUTE_A */
#include "class/clc597.h"      /* TURING_A (3D) -- graphics golden-context prime */
#include "alloc/alloc_channel.h" /* NV_CHANNEL_ALLOC_PARAMS */
#include "ctrl/ctrla06f.h"     /* NVA06F_CTRL_CMD_GPFIFO_SCHEDULE */
#include "ctrl/ctrl906f.h"     /* NV906F_CTRL_CMD_GET_MMU_FAULT_INFO */
#include "kernel/gpu/fifo/kernel_fifo.h" /* kfifoGetChannelClassId / UserdSizeAlign */
#include "kernel/gpu/fifo/kernel_channel.h" /* CliGetKernelChannel / runlist / USERD memdesc */
#include "class/cl906f.h"      /* GP_ENTRY + DMA method encoding (Fermi format, current) */
#include "class/clc46f.h"      /* TURING_CHANNEL_GPFIFO_A host methods + Nvc46fControl */
#include "class/clc570.h"      /* NVC570_DISPLAY (display parent, hw cursor) */
#include "class/clc37d.h"      /* NVC37D DMA method encoding (display core pushbuffer) */
#include "class/clc57d.h"      /* NVC57D_CORE_CHANNEL_DMA + head cursor methods */
#include "class/clc57e.h"      /* NVC57E_WINDOW_CHANNEL_DMA (ISO surface flip) */
#include "class/clc57a.h"      /* NVC57A_CURSOR_IMM_CHANNEL_PIO (position PIO) */
#include "class/cl0002.h"      /* NV01_CONTEXT_DMA (display ctxdmas) */
#include "mem_mgr/mem.h"       /* Memory / memGetByHandle */
#include "gpu/mem_mgr/heap.h"  /* HEAP_OWNER_RM_CLIENT_GENERIC */
#include "gpu/mem_sys/kern_mem_sys.h" /* kmemsysGetStaticConfig: modos de comptag */
#include "g_hal_register.h"
/* Step 10 (CE memset/copy + readback verify) */
#include "gpu/mem_mgr/mem_mgr.h"
#include "gpu/mem_mgr/mem_desc.h"
#include "gpu/mem_mgr/ce_utils.h"
#include "kernel/gpu/mem_mgr/channel_utils.h" /* NV_PUSH_* + channelWaitForFreeEntry */
#include "class/clc5b5.h"      /* TURING_DMA_COPY_A: PITCH_IN/OUT, MULTI_LINE */
#include "ctrl/ctrl0050.h"
#include "gpu/bus/kern_bus.h"
#include "published/turing/tu102/dev_vm.h" /* NV_VIRTUAL_FUNCTION_DOORBELL (direct-submit fast path) */

/*
 * Real, vendored (src/nvidia/src/kernel/core/system.c), but its declaring
 * header (rmosxfac.h) is not part of the vendored include surface --
 * declared here directly instead.
 */
extern NV_STATUS coreInitializeRm(void);

/*
 * TEMPORARY: checkpoint tracing to find exactly where real hardware hung
 * during the first-ever exercise of this call chain (gpustep5 froze the
 * machine solid, confirmed on real Turing hardware -- no output at all
 * reached /proc/gpustep5, so the hang is somewhere in here or deeper).
 * nv_printf (vendor/glue.c) forwards straight to Eclipse's synchronous
 * console logger, so whatever printed last before a freeze pinpoints the
 * exact call that never returns. Remove once the real hang is found.
 */
extern int nv_printf(unsigned int debuglevel, const char *printf_format, ...);
#define ECLIPSE_TRACE(msg) nv_printf(0, "[eclipse-rm-trace] " msg "\n")

/*
 * 580.178.04 replaced RM_API's long-argument dma Map/Unmap entry points with
 * the same struct-based parameter blocks the NvRmMapMemoryDma() user ABI has
 * always used (NVOS46_PARAMETERS / NVOS47_PARAMETERS), so `eclipseRmApiMapDma(pRmApi,
 * hClient, hDevice, ...)` no longer compiles. These two shims keep the old
 * call shape at the call sites below rather than open-coding a parameter block
 * at each one.
 *
 * Faithful to 570.144's rmapiMapWithSecInfo (mapping.c): that version
 * portMemSet its RS_INTER_MAP_PARAMS to 0 and then filled exactly the fields
 * below, so leaving the newer inputs (flags2, kindOverride) zeroed reproduces
 * the pre-bump behaviour field for field. dmaOffset stays in/out for the same
 * reason it was a NvU64* before: with DMA_OFFSET_FIXED_TRUE (the vm_bind path)
 * it is an INPUT, everywhere else an output.
 */
static NV_STATUS eclipseRmApiMapDma(RM_API *pRmApi, NvHandle hClient, NvHandle hDevice,
                                    NvHandle hMemCtx, NvHandle hMemory, NvU64 offset,
                                    NvU64 length, NvU32 flags, NvU64 *pDmaOffset)
{
    NVOS46_PARAMETERS parms;
    NV_STATUS status;

    portMemSet(&parms, 0, sizeof(parms));
    parms.hClient   = hClient;
    parms.hDevice   = hDevice;
    parms.hDma      = hMemCtx;
    parms.hMemory   = hMemory;
    parms.offset    = offset;
    parms.length    = length;
    parms.flags     = flags;
    parms.dmaOffset = (pDmaOffset != NULL) ? *pDmaOffset : 0;

    status = pRmApi->Map(pRmApi, &parms);

    if (pDmaOffset != NULL)
    {
        *pDmaOffset = parms.dmaOffset;
    }
    return status;
}

static NV_STATUS eclipseRmApiUnmapDma(RM_API *pRmApi, NvHandle hClient, NvHandle hDevice,
                                      NvHandle hMemCtx, NvU32 flags, NvU64 dmaOffset,
                                      NvU64 size)
{
    NVOS47_PARAMETERS parms;

    portMemSet(&parms, 0, sizeof(parms));
    parms.hClient   = hClient;
    parms.hDevice   = hDevice;
    parms.hDma      = hMemCtx;
    parms.flags     = flags;
    parms.dmaOffset = dmaOffset;
    parms.size      = size;

    return pRmApi->Unmap(pRmApi, &parms);
}

/*
 * Also 580.178.04: kfifoUpdateUsermodeDoorbell lost its trailing runlistId
 * argument (3 params now, and the _HAL macro forwards 3). Dropping it at the
 * call sites below is behaviour-preserving on Turing -- 570.144's
 * kfifoUpdateUsermodeDoorbell_TU102 already ignored runlistId entirely, and
 * 580's body is otherwise identical (the same single GPU_VREG_WR32 to
 * NV_VIRTUAL_FUNCTION_DOORBELL). kbusFlushPcieForBar0Doorbell_HAL is
 * unchanged, so the flush-then-ring pairing stays as it was.
 */

/*
 * Eclipse's implementation of the osRmInitRm platform hook, called from
 * the real sysConstruct_IMPL (system.c) during OBJSYS construction --
 * the portable subset of what Linux's osinit.c version does: register
 * every generated HAL module (TU10X first -- the user's TU106 included)
 * and set up the default ThreadState flags (same four flags as the real
 * Linux implementation). The Linux-only parts (module-param registry
 * import, PCIe-Gen3 regkey plumbing, S0ix checks, nvlog re-init) have no
 * Eclipse equivalent yet and are deliberately omitted.
 */
NV_STATUS osRmInitRm(void)
{
    NV_STATUS status;

    ECLIPSE_TRACE("osRmInitRm: before REGISTER_ALL_HALS");
    status = REGISTER_ALL_HALS();
    ECLIPSE_TRACE("osRmInitRm: after REGISTER_ALL_HALS");
    if (status != NV_OK)
    {
        return status;
    }

    threadStateInitSetupFlags(THREAD_STATE_SETUP_FLAGS_ENABLED |
                              THREAD_STATE_SETUP_FLAGS_TIMEOUT_ENABLED |
                              THREAD_STATE_SETUP_FLAGS_SLI_LOGIC_ENABLED |
                              THREAD_STATE_SETUP_FLAGS_DO_NOT_INCLUDE_SLEEP_TIME_ENABLED);
    ECLIPSE_TRACE("osRmInitRm: done");

    return NV_OK;
}

/*
 * Eclipse's implementation of the osInitMapping platform hook, called
 * from the real kbifConstructEngine -> kbifInit (kernel_bif.c:130) with
 * NV_CHECK_OK_OR_RETURN, so whatever this returns decides whether
 * gpuStatePreInit gets past BIF. The os_boundary.rs stub returned
 * NV_ERR_NOT_SUPPORTED, which is why gpuStatePreInit failed at stage 4
 * on the console GPU with "NV_ERR_NOT_SUPPORTED (0x56) returned from
 * osInitMapping(pGpu) @ kernel_bif.c:130" and the card ended up with no
 * RM at all (PFB_CSTATUS 0xbadf5040, every runlist zero).
 *
 * The portable part of Linux's version (osinit.c:1260) is two PCI
 * config-space writes through the GPU's own NV_PCFG BAR0 window, which
 * is just MMIO on Eclipse too (gpuWriteBusConfigReg_GM107 -> GPU_REG_WR32):
 * clear the expansion-ROM base address, because some PCI BIOSes leave
 * the ROM mapped where it can collide, and max out the PCI latency
 * timer. The Linux-only parts are deliberately omitted: initCoreLogic()
 * belongs to the chipset/core-logic object Eclipse does not build, and
 * nvp->flags |= NV_INIT_FLAG_CORE_LOGIC is private state of nv_priv_t,
 * a struct that only the Linux platform layer has.
 */
NV_STATUS eclipse_rm_os_init_mapping(OBJGPU *pGpu)
{
    if (pGpu == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }

    /* Some PCI BIOSes leave the ROM mapped, which can collide. Disable it. */
    GPU_BUS_CFG_WR32(pGpu, NV_CONFIG_PCI_NV_12, 0);

    /* Make sure our PCI latency timer is sufficient (max it out). */
    GPU_BUS_CFG_WR32(pGpu, NV_CONFIG_PCI_NV_3,
        DRF_DEF(_CONFIG, _PCI_NV_3, _LATENCY_TIMER, _248_CLOCKS));

    ECLIPSE_TRACE("osInitMapping: ROM disabled, latency timer maxed");

    return NV_OK;
}

/*
 * Brings up the real RM core exactly the way NVIDIA's own driver does:
 * tlsInitialize() (as kernel-open's interface layer does before touching
 * RM) followed by coreInitializeRm() (system.c) -- which runs
 * portInitialize, NVLOG_INIT, DBG_INIT, then constructs OBJSYS, whose
 * real constructor performs the entire remaining init sequence
 * (osRmInitRm above, RmInitCpuInfo, rmLocksAlloc, threadStateGlobalAlloc,
 * rmapiInitialize, ...). Call exactly once, before eclipse_rm_attach_gpu.
 */
NV_STATUS eclipse_rm_init_core(void)
{
    NV_STATUS status;

    ECLIPSE_TRACE("init_core: before tlsInitialize");
    status = tlsInitialize();
    ECLIPSE_TRACE("init_core: after tlsInitialize");
    if (status != NV_OK)
    {
        return status;
    }

    ECLIPSE_TRACE("init_core: before coreInitializeRm");
    status = coreInitializeRm();
    ECLIPSE_TRACE("init_core: after coreInitializeRm, done");
    if (status != NV_OK)
    {
        return status;
    }

    /*
     * Eclipse diagnostic (not NVIDIA's): make the RM narrate the attach
     * chain. In a release build nvlog_printf.c's nvDbg_PrintMsg filters
     * every NV_PRINTF below LEVEL_ERROR (debuglevel_min = LEVEL_ERROR),
     * and the RmMsg override string that would lower that threshold is
     * only ever populated by nvDbgInitRmMsg() -- which lives in the Linux
     * platform layer (osReadRegistryString of NV_REG_STR_RM_MSG) that
     * Eclipse does not vendor, so RmMsg stays empty (bss) and all of
     * NVIDIA's own INFO/NOTICE step tracing is silently dropped. That's
     * why a graceful failure like gpumgrAttachGpu returning 0x40
     * (NV_ERR_INVALID_STATE) reaches us with no RM-side explanation on
     * the console at all.
     *
     * Populate RmMsg directly with a *targeted* rule. Per the RmMsg
     * grammar (nvlog_printf.c: `"dmanv50.c" - enable all printfs in
     * dmanv50.c`), a bare filename forces every printf level in that file
     * to print. Scope it to just the two files the attach walks --
     * gpu.c (gpuPostConstruct / gpuDetermineVirtualMode / child-engine
     * construction) and gpu_mgr.c (gpumgrAttachGpu /
     * _gpumgrDetermineConfComputeCapabilities) -- so the last step before
     * the failure is visible without flooding the console (and scrolling
     * the critical line off a monitor-only bring-up box) with every
     * subsystem's INFO spam. Written here, once, after DBG_INIT (inside
     * coreInitializeRm) has run and before eclipse_rm_attach_gpu.
     */
    {
        extern char RmMsg[];
        /*
         * RmMsg grammar (nvDbgRmMsgCheck, nvlog_printf.c): a comma-separated
         * list of nouns; each noun is substring-matched (nv_strnstr) against
         * the source filename, and a hit forces every printf level in that
         * file to print regardless of the release build's LEVEL_ERROR
         * threshold. So the bare substring "kernel_gsp" enables all six
         * kernel_gsp*.c files (kernel_gsp.c orchestration plus the per-arch
         * kernel_gsp_tu102/ga102/gh100/booter_tu102.c that run the actual
         * GSP bootstrap), and "kernel_falcon" enables the FALCON reset/RISC-V
         * bring-up files. This makes the GSP boot narrate itself live: each
         * NV_PRINTF reaches log::warn! -> the graphic console synchronously
         * (drivers/.../nvidia_hooks.rs), so on a hard hang inside
         * kgspBootstrap the LAST line left on the monitor pinpoints which
         * FALCON/Booter/FWSEC step wedged -- the captured /proc/gpustep6
         * buffer is useless for a hang because it is only flushed when the
         * read returns. The chatty post-boot log-polling (kgspStartLogPolling)
         * runs only after _kgspBootGspRm succeeds, so enabling kernel_gsp.c
         * does not flood a boot that hangs before then. gpu.c/gpu_mgr.c stay
         * for the attach (gpustep5) narration.
         */
        /*
         * eng_state.c added for step 9: gpuStatePreInit failed with a silent
         * NV_ERR_STATE_IN_USE (0x63) from some engine's StatePreInit (no
         * assert printed). engstateLogStateTransitionPost prints
         * "Engine %s state change: ..." at LEVEL_INFO for every engine the
         * state machine touches, so with this rule the LAST engine line
         * before the 0x63 names the culprit.
         */
        /*
         * kernel_graphics added for step 9 postLoad: gpuStateLoad reaches the
         * Post-Load phase (KernelBus/BAR2 passed, KernelCE loaded) then faults
         * with a NULL write (vaddr 0x90) after a burst of ~23 GSP RPCs. That
         * RPC count matches kgraphicsStatePostLoad -> kgraphicsLoadStaticInfo,
         * which issues ~12 internal STATIC_KGR_GET_* controls plus the GR
         * internal client/device/subdevice allocs. Enabling kernel_graphics
         * makes that engine narrate itself so the last line before the fault
         * confirms whether GR static-info load is the crasher (its eng_state
         * "state change" line never prints -- it dies mid-postLoad).
         */
        static const char rule[] = "gpu.c,gpu_mgr.c,kernel_gsp,kernel_falcon,eng_state.c,kernel_graphics";
        unsigned int i;
        for (i = 0; rule[i] != '\0'; i++)
        {
            RmMsg[i] = rule[i];
        }
        RmMsg[i] = '\0';
    }

    return status;
}

/*
 * Real equivalent of osInitNvMapping's GPU-attach sequence, packaging
 * Eclipse's own PCI/BAR discovery (from drivers/src/display/nvidia.rs)
 * into the real GPUATTACHARG struct instead of nv_state_t.
 *
 * bar0_phys/bar0_virt/bar0_len: BAR0, the MMIO register aperture.
 * bar1_phys/bar1_len: BAR1, the framebuffer/VRAM aperture (not mapped
 * by Eclipse ahead of time the way BAR0 is, matching
 * osInitNvMapping's own `fbBaseAddr = (GPUHWREG*) 0 // not mapped`).
 * bar2_phys/bar2_len: BAR2 (NVIDIA logical index IMEM), the small
 * instance-memory aperture. Becomes GPUATTACHARG.instPhysAddr/instLength,
 * matching osinit.c:708 (nv->bars[NV_GPU_BAR_INDEX_IMEM]); required for the
 * BAR2 MMU self-test (kbusVerifyBar2) during gpuStateInit.
 */
static NV_STATUS _eclipse_rm_attach_gpu_body(
    NvU32 domain,
    NvU8  bus,
    NvU8  device,
    NvU64 bar0_phys,
    void *bar0_virt,
    NvU64 bar0_len,
    NvU64 bar1_phys,
    NvU64 bar1_len,
    NvU64 bar2_phys,
    NvU64 bar2_len,
    NvU32 *pDeviceInstance)
{
    NvU32 gpuInstance = 0;
    NvU32 deviceInstance = 0;
    NvU32 gpuId;
    NvU64 gpuDomainBusDevice;
    GPUATTACHARG gpuAttachArg;
    NV_STATUS status;

    /*
     * gpumgrAttachGpu's first line is
     * NV_ASSERT_OR_RETURN(rmapiLockIsOwner(), NV_ERR_INVALID_LOCK_STATE)
     * (gpu_mgr.c) -- the real driver always attaches with the RM API lock
     * held, so take it the same way sysConstruct's own internal callers
     * do (API_LOCK_FLAGS_NONE = exclusive write).
     */
    ECLIPSE_TRACE("attach_gpu: before rmapiLockAcquire");
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    ECLIPSE_TRACE("attach_gpu: after rmapiLockAcquire");
    if (status != NV_OK)
    {
        return status;
    }

    /*
     * Register the GPU in OBJGPUMGR's probedGpus table BEFORE attach, the
     * same thing the real Linux probe (RmInitGpuInfoWithRmApi in
     * arch/nvalloc/unix/src/osinit.c) does. Without this, gpumgrAttachGpu's
     * very first child call (_gpumgrCreateGpu -> gpumgrGetRegisteredIds)
     * finds no probedGpus entry matching this DBDF and returns 0x57
     * (NV_ERR_OBJECT_NOT_FOUND) before OBJGPU is even constructed -- which
     * is exactly the error real hardware just reported. gpuId and
     * gpuDomainBusDevice are derived from the same (domain,bus,device) as
     * the attach arg's nvDomainBusDeviceFunc, matching osinit.c's use of
     * gpuGenerate32BitId / gpuEncodeDomainBusDevice.
     */
    gpuId              = gpuGenerate32BitId(domain, bus, device);
    gpuDomainBusDevice = gpuEncodeDomainBusDevice(domain, bus, device);
    ECLIPSE_TRACE("attach_gpu: before gpumgrRegisterGpuId");
    status = gpumgrRegisterGpuId(gpuId, gpuDomainBusDevice);
    ECLIPSE_TRACE("attach_gpu: after gpumgrRegisterGpuId");
    if (status != NV_OK)
    {
        rmapiLockRelease();
        return status;
    }

    /*
     * The whole attach path needs "expanded GPU visibility" on this thread,
     * exactly as RmInitAdapter enables it around osInitNvMapping
     * (osinit.c:2039, comment: "Initialization path requires expanded GPU
     * visibility in GPUMGR in order to access the GPU undergoing
     * initialization"). Without it, gpumgrGetGpu (gpu_mgr.c:500) refuses to
     * return a GPU whose PDB_PROP_GPU_STATE_INITIALIZED is still false --
     * which it is during attach -- so gpumgrAttachGpu's own
     * `pGpu = gpumgrGetGpu(...)` (gpu_mgr.c:1538) returns NULL and the very
     * next line dereferences it (pGpu->gpuInstance), the real
     * [KERNEL PAGE FAULT] READ @ 0x7cc (offset of gpuInstance in a NULL
     * OBJGPU) hardware just reported at gpu_mgr.c:1540.
     */
    ECLIPSE_TRACE("attach_gpu: before gpumgrThreadEnableExpandedGpuVisibility");
    status = gpumgrThreadEnableExpandedGpuVisibility();
    ECLIPSE_TRACE("attach_gpu: after gpumgrThreadEnableExpandedGpuVisibility");
    if (status != NV_OK)
    {
        gpumgrUnregisterGpuId(gpuId);
        rmapiLockRelease();
        return status;
    }

    ECLIPSE_TRACE("attach_gpu: before gpumgrAllocGpuInstance");
    status = gpumgrAllocGpuInstance(&gpuInstance);
    ECLIPSE_TRACE("attach_gpu: after gpumgrAllocGpuInstance");
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        gpumgrUnregisterGpuId(gpuId);
        rmapiLockRelease();
        return status;
    }

    ECLIPSE_TRACE("attach_gpu: before rmGpuLockAlloc");
    status = rmGpuLockAlloc(gpuInstance);
    ECLIPSE_TRACE("attach_gpu: after rmGpuLockAlloc");
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        gpumgrUnregisterGpuId(gpuId);
        rmapiLockRelease();
        return status;
    }

    ECLIPSE_TRACE("attach_gpu: before gpumgrCreateDevice");
    status = gpumgrCreateDevice(&deviceInstance, NVBIT(gpuInstance), NULL);
    ECLIPSE_TRACE("attach_gpu: after gpumgrCreateDevice");
    if (status != NV_OK)
    {
        rmGpuLockFree(gpuInstance);
        gpumgrThreadDisableExpandedGpuVisibility();
        gpumgrUnregisterGpuId(gpuId);
        rmapiLockRelease();
        return status;
    }

    portMemSet(&gpuAttachArg, 0, sizeof(gpuAttachArg));
    gpuAttachArg.devPhysAddr           = bar0_phys;
    gpuAttachArg.regBaseAddr           = (GPUHWREG *)bar0_virt;
    gpuAttachArg.regLength             = bar0_len;
    gpuAttachArg.fbPhysAddr            = bar1_phys;
    gpuAttachArg.fbBaseAddr            = (GPUHWREG *)0; /* not mapped, same as real driver */
    /*
     * BAR1's PCI size, not the VRAM size: osInitNvMapping sets
     * fbLength = nv->fb->size, nv->fb being bars[NV_GPU_BAR_INDEX_FB]
     * (nv-pci.c). Without resizable BAR the two differ (256 MiB of aperture
     * on an 8 GiB RTX 2060 SUPER); drivers/src/display/nvidia.rs passes
     * info.fb_size, the BAR1 the PCI scan sized and that the rest of that
     * driver uses as BAR1. On bare metal the RM keeps it only as
     * pGpu->fbLength (gpu_mgr.c) for the VALIDATE_MEM_MAP_REQUEST range
     * check; its BAR1 sizes come from GSP (kern_bus.c).
     */
    gpuAttachArg.fbLength              = bar1_len;
    /*
     * BAR2 / IMEM instance-memory aperture. osinit.c:708 sets
     * instPhysAddr = nv->bars[NV_GPU_BAR_INDEX_IMEM].cpu_address,
     * instBaseAddr = 0 (not mapped), instLength = that BAR's size. RM
     * programs BAR2 from instPhysAddr; without it kbusVerifyBar2_GM107's
     * MMU self-test write cannot reach VRAM and gpuStateInit fails 0x72.
     */
    gpuAttachArg.instPhysAddr          = bar2_phys;
    gpuAttachArg.instBaseAddr          = (GPUHWREG *)0; /* not mapped, same as real driver */
    gpuAttachArg.instLength            = bar2_len;
    nv_printf(0, "[eclipse-rm-trace] attach_gpu: BAR2/IMEM instPhysAddr=0x%llx instLength=0x%llx\n",
              (unsigned long long)bar2_phys, (unsigned long long)bar2_len);
    gpuAttachArg.intLine               = 0;
    gpuAttachArg.nvDomainBusDeviceFunc = gpuEncodeDomainBusDevice(domain, bus, device);
    // NV_IOVA_DOMAIN_NONE/NV0000_CTRL_NO_NUMA_NODE live in headers this
    // build doesn't otherwise need to pull in (nv.h is Linux-specific;
    // the ctrl0000 NUMA sentinel wasn't worth a whole extra header for
    // two fields) -- both are just "not applicable" sentinels for a
    // plain PCIe GPU with no SMMU/NUMA, using this codebase's universal
    // NvU32/NvS32 "none" conventions (all-ones / -1) instead.
    gpuAttachArg.iovaspaceId           = 0xFFFFFFFFu;
    gpuAttachArg.cpuNumaNodeId         = -1;
    gpuAttachArg.pOsAttachArg          = NULL;

    /*
     * Run as a GSP firmware client, NOT monolithic RM. This is the single
     * most important attach flag for a Turing GPU on the open kernel
     * modules: the real Linux driver sets nv->request_fw_client_rm =
     * NV_TRUE whenever the GSP firmware image loads successfully
     * (osinit.c:1946, RmInitGspFirmware) -- which for our TU106 it does,
     * gsp.bin is present -- and then copies it straight into the attach
     * arg (osinit.c:884: `gpuAttachArg->bRequestFwClientRm =
     * nv->request_fw_client_rm`). From there gpumgrGetGpuHalFactor ->
     * gpumgrCheckRmFirmwarePolicy turns it into isFwClient=TRUE (TU106 is
     * >= TU100 so _gpumgrIsRmFirmwareCapableChip passes), which selects
     * RM_RUNTIME_VARIANT_PF_KERNEL_ONLY and makes IS_GSP_CLIENT(pGpu) true
     * for the whole engine topology.
     *
     * Leaving this NV_FALSE (the portMemSet default) selected
     * RM_RUNTIME_VARIANT_PF_MONOLITHIC -- a full-fat monolithic RM that
     * the open kernel modules do not support on Turing+ (GSP is enabled by
     * default for every TU100+ chip per gpumgrIsDeviceRmFirmwareCapable),
     * so gpuPostConstruct built the wrong, unsupported engine topology.
     * That mismatch is the prime suspect for the graceful
     * NV_ERR_INVALID_STATE (0x40) gpumgrAttachGpu returns on real
     * hardware. GSP is only *constructed* during attach here; it is not
     * booted until eclipse_rm_init_gsp (gpustep6, kgspInitRm), so this
     * does not itself touch GSP hardware.
     */
    gpuAttachArg.bRequestFwClientRm    = NV_TRUE;

    /*
     * Pass gpuInstance (from gpumgrAllocGpuInstance), NOT deviceInstance
     * (from gpumgrCreateDevice) -- osinit.c:889 does exactly this:
     * `gpumgrAttachGpu(*pDeviceReference, ...)` where *pDeviceReference is
     * the gpuInstance filled by gpumgrAllocGpuInstance at osinit.c:793.
     * gpumgrAttachGpu constructs the OBJGPU at index gpuInstance and looks
     * it back up by the same gpuInstance (gpu_mgr.c:1531/1538), so the
     * argument must be the gpuInstance, not the device grouping index.
     */
    ECLIPSE_TRACE("attach_gpu: before gpumgrAttachGpu");
    status = gpumgrAttachGpu(gpuInstance, &gpuAttachArg);
    ECLIPSE_TRACE("attach_gpu: after gpumgrAttachGpu");
    if (status != NV_OK)
    {
        gpumgrDestroyDevice(deviceInstance);
        rmGpuLockFree(gpuInstance);
        gpumgrThreadDisableExpandedGpuVisibility();
        gpumgrUnregisterGpuId(gpuId);
        rmapiLockRelease();
        return status;
    }

    /*
     * Return gpuInstance (not deviceInstance): the GSP-boot path
     * (eclipse_rm_init_gsp) uses this value with gpumgrGetGpu, which is
     * keyed by gpuInstance.
     */
    if (pDeviceInstance != NULL)
    {
        *pDeviceInstance = gpuInstance;
    }

    gpumgrThreadDisableExpandedGpuVisibility();
    rmapiLockRelease();
    ECLIPSE_TRACE("attach_gpu: done, OK");
    return NV_OK;
}

/*
 * Public attach entry: registers a THREAD_STATE_NODE around the body, like
 * every real RM entry point (see the identical bracket and rationale in
 * eclipse_rm_init_gsp -- without a node, threadStateGetCurrent() returns
 * NV_ERR_OBJECT_NOT_FOUND and explicit-timeout RM waits abort on their first
 * gpuCheckTimeout instead of waiting).
 */
NV_STATUS eclipse_rm_attach_gpu(
    NvU32 domain,
    NvU8  bus,
    NvU8  device,
    NvU64 bar0_phys,
    void *bar0_virt,
    NvU64 bar0_len,
    NvU64 bar1_phys,
    NvU64 bar1_len,
    NvU64 bar2_phys,
    NvU64 bar2_len,
    NvU32 *pDeviceInstance)
{
    THREAD_STATE_NODE threadState;
    NV_STATUS status;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = _eclipse_rm_attach_gpu_body(domain, bus, device,
                                         bar0_phys, bar0_virt, bar0_len,
                                         bar1_phys, bar1_len,
                                         bar2_phys, bar2_len, pDeviceInstance);
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * Boots GSP-RM via the vendored, unmodified kgspInitRm (kernel_gsp.c).
 * Only the raw gsp.bin bytes are supplied: RM parses the image/signature
 * sections out of pBuf itself (_kgspPrepareGspRmBinaryImage), and
 * self-allocates the Booter Load/Unload ucodes and the RISC-V bootloader
 * stub from BINDATA_ARCHIVE blobs already compiled into this vendored
 * core (kernel_gsp_booter.c's kgspGetBinArchiveBooterLoadUcode_HAL /
 * kernel_gsp.c's kgspGetGspRmBootUcodeStorage_HAL) rather than from any
 * file Eclipse provides -- confirmed those are NOT external-file reads.
 *
 * pGpu->isGspClient defaults to NV_TRUE for any non-Tegra chip under the
 * PF_KERNEL_ONLY RM variant (__nvoc_init_dataField_OBJGPU in
 * g_gpu_nvoc.c), which is what a discrete-GPU build like this one
 * selects, so Eclipse doesn't need to force it on.
 */
NV_STATUS eclipse_rm_init_gsp(NvU32 gpuInstance, const void *pBuf, NvU32 size)
{
    OBJGPU *pGpu;
    KernelGsp *pKernelGsp;
    GSP_FIRMWARE gspFw;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;

    /*
     * Register a THREAD_STATE_NODE for this bring-up call, exactly like every
     * real RM entry point does (rmapi/*.c: threadStateInit(&threadState,
     * THREAD_STATE_FLAGS_NONE) around the work). Without it,
     * threadStateGetCurrent() fails with NV_ERR_OBJECT_NOT_FOUND (0x57), and
     * any RM wait that uses an EXPLICIT timeout (not GPU_TIMEOUT_DEFAULT)
     * aborts on its FIRST gpuCheckTimeout call instead of waiting:
     * timeoutCheck always consults threadStateCheckTimeout in addition to the
     * local timer, and only falls back to the local timer when
     * USE_THREAD_STATE was set (i.e. only for GPU_TIMEOUT_DEFAULT waits).
     * Real-hardware consequence: GspStatusQueueInit's 4-second wait for
     * GSP-RM to link the status queue died at retries=0 with 0x57 whenever
     * GSP-RM was not ALREADY ready on the first poll -- a boot-to-boot race
     * (one boot hit it, the previous one did not).
     */
    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);

    /*
     * Same expanded-visibility requirement as the attach path: the GPU is
     * attached but not yet PDB_PROP_GPU_STATE_INITIALIZED at this point, so
     * gpumgrGetGpu (gpu_mgr.c:500) would return NULL without it. gpuInstance
     * is the value eclipse_rm_attach_gpu returned (it is keyed by
     * gpuInstance, not the device grouping index).
     */
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return NV_ERR_INVALID_ARGUMENT;
    }

    pKernelGsp = GPU_GET_KERNEL_GSP(pGpu);
    if (pKernelGsp == NULL)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return NV_ERR_NOT_SUPPORTED;
    }

    portMemSet(&gspFw, 0, sizeof(gspFw));
    gspFw.pBuf = pBuf;
    gspFw.size = size;

    /*
     * Guaranteed-visible bracket around the vendored kgspInitRm. ECLIPSE_TRACE
     * goes straight to nv_printf -> log::warn! -> the graphic console, bypassing
     * the RM's LEVEL_ERROR release filter, so this line lands on the monitor
     * synchronously the instant it runs. If the box hard-hangs inside GSP boot
     * (kgspBootstrap polling a FALCON/Booter register that never settles, IRQs
     * off, no timeout possible), the "before kgspInitRm" line is the proof the
     * live console path works and the freeze is inside kgspInitRm; the
     * finer-grained "NVRM: ..." lines that follow (enabled via the kernel_gsp/
     * kernel_falcon RmMsg rule in eclipse_rm_init_core) then pinpoint the exact
     * step. The captured /proc/gpustep6 buffer cannot show any of this on a
     * hang because it is only returned once the read completes.
     */
    ECLIPSE_TRACE("init_gsp: before kgspInitRm (GSP bootstrap begins)");

    /*
     * The GSP bootstrap hard-hangs the whole box in kgspExecuteSequencerCommand
     * _TU102's SEC2 GSP-RM resume: gpuTimeoutCondWait polls a scratch register
     * that never handshakes, and the loop is only bounded if pGpu->timeoutData
     * carries a real timer-source flag (GPU_TIMEOUT_FLAGS_OSTIMER) -- otherwise
     * _checkTimeout returns NV_OK forever and the CPU spins with interrupts off
     * (verified: the box stays frozen indefinitely, never printing the SEC2
     * timeout error). timeoutData is normally armed by timeoutInitializeGpuDefault
     * inside gpuPostConstruct, which Eclipse's minimal attach may not run -- so
     * arm it explicitly here, right before the boot, and narrate the before/after
     * so we can see whether it was uninitialised (defaultFlags == 0) on this box.
     * timeoutInitializeGpuDefault just recomputes from osGetTimeoutParams (which
     * now returns OSTIMER + 4s), so calling it again is harmless if it already ran.
     */
    nv_printf(0, "[eclipse-rm-trace] init_gsp: timeoutData BEFORE arm: defaultFlags=0x%x defaultus=%u\n",
              pGpu->timeoutData.defaultFlags, pGpu->timeoutData.defaultus);
    timeoutInitializeGpuDefault(&pGpu->timeoutData, pGpu);
    nv_printf(0, "[eclipse-rm-trace] init_gsp: timeoutData AFTER  arm: defaultFlags=0x%x defaultus=%u\n",
              pGpu->timeoutData.defaultFlags, pGpu->timeoutData.defaultus);

    /*
     * kgspInitRm's lock contract (matching Linux's RmInitAdapter, which always
     * calls it with the RM API lock held): _kgspBootGspRm's relaxed-init path
     * (default-ON for Unix, _kgspShouldRelaxGspInitLocking) unconditionally
     * does rmapiLockRelease() before kgspBootstrap and rmapiLockAcquire()
     * afterwards (_kgspBootReacquireLocks). Calling kgspInitRm WITHOUT owning
     * the API lock made that release corrupt the rwlock state, and the
     * post-boot reacquire then spun forever inside portSync -- silently: no
     * MMIO (no GSPF probe lines) and no osSpinLoop (no heartbeats). That was
     * the machine freeze right after "GSP FW RM ready." on real hardware,
     * three boots in a row. The GPU locks need no action here: kgspInitRm
     * acquires them itself into gpusLockedMask and releases them at its own
     * exit.
     */
    ECLIPSE_TRACE("init_gsp: acquiring RM API lock (kgspInitRm contract)");
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    status = kgspInitRm(pGpu, pKernelGsp, &gspFw);
    ECLIPSE_TRACE("init_gsp: after kgspInitRm (GSP bootstrap returned)");
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * osPackageRegistry -- OUR implementation (the real one lives in the excluded
 * arch/nvalloc/unix/src/registry.c and depends on the Linux nv_state_t
 * registry chain Eclipse does not have). The GSP SET_REGISTRY RPC
 * (rpcSetRegistry_v17_00, kernel_gsp.c:3376 via kgspQueueAsyncInitRpcs) hands
 * GSP-RM the set of driver registry-key overrides: the DWORD keys of
 * `nvidia.registry=` (registry.rs), packed as RmPackageRegistry packs
 * NVreg_RegistryDwords -- the entry table, then each name, NUL-terminated.
 * With none set the table is well-formed and empty (header only), and GSP-RM
 * applies its own built-in defaults. We must return NV_OK for an empty table
 * rather than the NV_WARN_NOTHING_TO_DO the Linux implementation returns,
 * because the RPC caller treats any status != NV_OK as failure and would
 * abort GSP boot.
 */
extern NvU32 eclipse_rm_registry_count(void);
extern NvU32 eclipse_rm_registry_entry(NvU32 index, NvU8 *name, NvU32 cap, NvU32 *value);

NV_STATUS osPackageRegistry(
    OBJGPU                *pGpu,
    PACKED_REGISTRY_TABLE *pRegTable,
    NvU32                 *pSize
)
{
    const NvU32 headerSize = (NvU32)NV_OFFSETOF(PACKED_REGISTRY_TABLE, entries);
    NvU32 numEntries = eclipse_rm_registry_count();
    NvU32 totalSize = headerSize + numEntries * (NvU32)sizeof(PACKED_REGISTRY_ENTRY);
    NvU32 dataOffset;
    NvU32 i;
    NvU8 *pByte;

    (void)pGpu;

    if (pSize == NULL)
        return NV_ERR_INVALID_ARGUMENT;

    for (i = 0; i < numEntries; i++)
        totalSize += eclipse_rm_registry_entry(i, NULL, 0, NULL);

    /* Sizing pass. */
    if (pRegTable == NULL)
    {
        *pSize = totalSize;
        return NV_OK;
    }

    /* Fill pass: caller-provided buffer must hold all of it. */
    if (*pSize < totalSize)
        return NV_ERR_BUFFER_TOO_SMALL;

    pByte = (NvU8 *)pRegTable;
    dataOffset = headerSize + numEntries * (NvU32)sizeof(PACKED_REGISTRY_ENTRY);
    for (i = 0; i < numEntries; i++)
    {
        PACKED_REGISTRY_ENTRY *pEntry = &pRegTable->entries[i];
        NvU32 value = 0;
        NvU32 len = eclipse_rm_registry_entry(i, &pByte[dataOffset],
                                              totalSize - dataOffset, &value);

        if (len == 0)
            return NV_ERR_INVALID_STATE;
        pEntry->nameOffset = dataOffset;
        pEntry->type       = REGISTRY_TABLE_ENTRY_TYPE_DWORD;
        pEntry->data       = value;
        pEntry->length     = sizeof(NvU32);
        dataOffset += len;
    }

    pRegTable->size       = totalSize;
    pRegTable->numEntries = numEntries;
    *pSize                = totalSize;

    return NV_OK;
}

/*
 * osMapGPU / osUnmapGPU -- OUR implementations (the real ones live in the
 * excluded arch/nvalloc/unix/src/os.c:1281). This was the step-9 gpuStateLoad
 * killer on real hardware: rmapiMapToCpu's ADDR_REGMEM branch
 * (mapping_cpu.c:645) maps a BAR0 register region through osMapGPU, and the
 * old Rust auto-stub had the wrong ABI -- it returned `*mut c_void` NULL
 * (which reads back as NV_STATUS 0 = NV_OK) and never wrote the
 * `NvP64 *pAddress` out-param. During kfifoStatePostLoad's
 * post-scheduling-enable callbacks, the internal CE scrubber/CeUtils channel
 * setup (memmgrScrubMapDoorbellRegion_GV100, mem_mgr_gv100.c) maps the
 * VOLTA_USERMODE_A doorbell region with exactly that path; the "successful"
 * stub left pChannel->pDoorbellRegion NULL, after which
 * pDoorbellRegisterOffset = NULL + NVC361_NOTIFY_CHANNEL_PENDING (0x90) and
 * bUseDoorbellRegister = NV_TRUE. The first CE work submission
 * (channelFillGpFifo, channel_utils.c:581) then did
 * MEM_WR32(pDoorbellRegisterOffset, token) -- the observed deterministic
 * [KERNEL PAGE FAULT] vaddr=0x90 flags=WRITE.
 *
 * Kernel-privilege mappings are, per NVIDIA's own implementation, just an
 * offset into the persistent BAR0 kernel mapping:
 * `portSafeAddU64((NvUPtr)pGpu->deviceMappings[0].gpuNvAddr, offset, pAddress)`
 * -- and Eclipse populates deviceMappings[0].gpuNvAddr with bar0_virt via
 * GPUATTACHARG.regBaseAddr (gpu_mgr.c:1783), so the same one-liner is fully
 * real here. A user-privilege mapping is os.c's too: the bus address of
 * the register window, through osMapPciMemoryUser (eclipse_rm_frontend.c),
 * which answers only while a user-mode client's call is in flight and
 * otherwise keeps answering NV_ERR_NOT_SUPPORTED.
 */
NV_STATUS osMapGPU(
    OBJGPU        *pGpu,
    RS_PRIV_LEVEL  privLevel,
    NvU64          offset,
    NvU64          length,
    NvU32          Protect,
    NvP64         *pAddress,
    NvP64         *pPriv
)
{
    NV_STATUS rmStatus = NV_OK;

    if (pGpu == NULL || pAddress == NULL)
        return NV_ERR_INVALID_ARGUMENT;

    if (privLevel >= RS_PRIV_LEVEL_KERNEL)
    {
        if (pGpu->deviceMappings[0].gpuNvAddr == NULL)
        {
            rmStatus = NV_ERR_INVALID_STATE;
        }
        else if (!portSafeAddU64((NvUPtr)pGpu->deviceMappings[0].gpuNvAddr,
                                 offset, (NvU64*)pAddress))
        {
            rmStatus = NV_ERR_INVALID_LIMIT;
        }
    }
    else
    {
        RmPhysAddr busAddress;
        if (!portSafeAddU64(pGpu->busInfo.gpuPhysAddr, offset, &busAddress))
        {
            rmStatus = NV_ERR_INVALID_LIMIT;
        }
        else
        {
            rmStatus = osMapPciMemoryUser(pGpu->pOsGpuInfo,
                                          busAddress,
                                          length,
                                          Protect,
                                          pAddress,
                                          pPriv,
                                          NV_FALSE);
        }
    }

    return rmStatus;
}

void osUnmapGPU(
    OS_GPU_INFO   *pOsGpuInfo,
    RS_PRIV_LEVEL  privLevel,
    NvP64          address,
    NvU64          length,
    NvP64          priv
)
{
    /*
     * Kernel mappings from osMapGPU above are windows into the persistent
     * BAR0 map -- nothing to unmap, exactly like the real driver. A user
     * mapping (os.c:1322 unmaps only those, through osUnmapPciMemoryUser)
     * left nothing behind either: osMapPciMemoryUser handed the client a
     * bus address to record and mmap, and the client's own mapping of it
     * lives until the client unmaps it, as a vma does on Linux.
     */
    (void)pOsGpuInfo;
    (void)privLevel;
    (void)address;
    (void)length;
    (void)priv;
}

/*
 * Step-7 readback: copy out the GspStaticConfigInfo the live GSP-RM returned
 * during kgspInitRm's GET_GSP_STATIC_INFO RPC. This is data generated BY the
 * firmware (GPU marketing name, VRAM geometry, VBIOS IDs), so displaying it
 * proves the CPU<->GSP RPC channel end-to-end beyond boot. Plain fixed-layout
 * out-struct (mirrored exactly in Rust, rm_init.rs) instead of formatting
 * here, so all string building stays on the Rust side.
 */
typedef struct EclipseGspInfo
{
    NvU8  gpuNameString[64];
    NvU8  gpuShortNameString[64];
    NvU64 fbLength;
    NvU32 fbBusWidth;
    NvU32 fbRamType;
    NvU32 l2CacheSize;
    NvU8  bVbiosValid;
    NvU32 vbiosSubVendor;
    NvU32 vbiosSubDevice;
} EclipseGspInfo;

NV_STATUS eclipse_rm_get_gsp_info(NvU32 gpuInstance, EclipseGspInfo *pInfo)
{
    OBJGPU *pGpu;
    GspStaticConfigInfo *pGSCI;
    NV_STATUS status;

    if (pInfo == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }

    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        return status;
    }

    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        return NV_ERR_INVALID_ARGUMENT;
    }

    pGSCI = GPU_GET_GSP_STATIC_INFO(pGpu);
    if (pGSCI == NULL)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        return NV_ERR_INVALID_STATE;
    }

    portMemSet(pInfo, 0, sizeof(*pInfo));
    portMemCopy(pInfo->gpuNameString, sizeof(pInfo->gpuNameString) - 1,
                pGSCI->gpuNameString, sizeof(pInfo->gpuNameString) - 1);
    portMemCopy(pInfo->gpuShortNameString, sizeof(pInfo->gpuShortNameString) - 1,
                pGSCI->gpuShortNameString, sizeof(pInfo->gpuShortNameString) - 1);
    pInfo->fbLength       = pGSCI->fb_length;
    pInfo->fbBusWidth     = pGSCI->fb_bus_width;
    pInfo->fbRamType      = pGSCI->fb_ram_type;
    pInfo->l2CacheSize    = pGSCI->l2_cache_size;
    pInfo->bVbiosValid    = pGSCI->bVbiosValid ? 1 : 0;
    pInfo->vbiosSubVendor = pGSCI->vbiosSubVendor;
    pInfo->vbiosSubDevice = pGSCI->vbiosSubDevice;

    gpumgrThreadDisableExpandedGpuVisibility();
    return NV_OK;
}

/*
 * Step-8: real RM API controls served by the live GSP-RM's own resource
 * server. On a GSP client, GPU_GET_PHYSICAL_RMAPI(pGpu)->Control was
 * replaced at attach time (initRpcObject -> rpcRmApiSetup, rpc_common.c)
 * with rpcRmApiControl_GSP -- a direct NV_VGPU_MSG_FUNCTION_GSP_RM_CONTROL
 * RPC that GSP-RM executes against ITS resource-server objects. The client/
 * subdevice handles for that are the GSP-side internal handles GSP-RM
 * advertised in GspStaticConfigInfo -- normally adopted into pGpu by
 * _gpuAllocateInternalObjects during gpuStatePreInit (gpu.c), which
 * Eclipse's minimal bring-up has not run, so adopt them here the same way.
 *
 * Three read-only controls, chosen to be served entirely by the firmware:
 * GPU name string, GPU GID/UUID (GSP computes it), and FB heap total/free
 * (dynamic data straight out of GSP-RM's live heap bookkeeping).
 */
typedef struct EclipseRmApiDemo
{
    NvU32 nameStatus;
    NvU8  name[64];
    NvU32 gidStatus;
    NvU32 gidLength;
    NvU8  gid[136];
    NvU32 fbStatus;
    NvU32 heapSizeKb;
    NvU32 heapFreeKb;
    NvU32 busWidth;
} EclipseRmApiDemo;

NV_STATUS eclipse_rm_step8(NvU32 gpuInstance, EclipseRmApiDemo *pOut)
{
    OBJGPU *pGpu;
    RM_API *pRmApi;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    GPU_MASK gpusLockedMask = 0;

    if (pOut == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->nameStatus = NV_ERR_NOT_READY;
    pOut->gidStatus  = NV_ERR_NOT_READY;
    pOut->fbStatus   = NV_ERR_NOT_READY;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);

    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }

    /*
     * Hold the API lock and this GPU's group lock across the RPC controls:
     * rpcWriteCommonHeader asserts rmDeviceGpuLockIsOwner, and
     * rpcRmApiControl_GSP only self-acquires (with a warning) as a fallback.
     */
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuGroupLockAcquire(pGpu->gpuInstance, GPU_LOCK_GRP_SUBDEVICE,
                                   GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT,
                                   &gpusLockedMask);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    /* Adopt the GSP-side internal handles (gpuStatePreInit's GSP-client
     * branch of _gpuAllocateInternalObjects, which we never ran). */
    if (pGpu->hInternalClient == 0)
    {
        GspStaticConfigInfo *pGSCI = GPU_GET_GSP_STATIC_INFO(pGpu);
        if (pGSCI == NULL || pGSCI->hInternalClient == 0)
        {
            status = NV_ERR_INVALID_STATE;
            goto unlock;
        }
        pGpu->hInternalClient = pGSCI->hInternalClient;
        pGpu->hInternalDevice = pGSCI->hInternalDevice;
        pGpu->hInternalSubdevice = pGSCI->hInternalSubdevice;
        rmapiControlCacheSetGpuAttrForObject(pGpu->hInternalClient,
                                             pGpu->hInternalSubdevice, pGpu);
        rmapiControlCacheSetGpuAttrForObject(pGpu->hInternalClient,
                                             pGpu->hInternalDevice, pGpu);
        nv_printf(0, "[eclipse-rm-trace] step8: adopted GSP internal handles client=0x%x subdevice=0x%x\n",
                  pGpu->hInternalClient, pGpu->hInternalSubdevice);
    }

    pRmApi = GPU_GET_PHYSICAL_RMAPI(pGpu);

    {
        NV2080_CTRL_GPU_GET_NAME_STRING_PARAMS nameParams;
        portMemSet(&nameParams, 0, sizeof(nameParams));
        nameParams.gpuNameStringFlags = NV2080_CTRL_GPU_GET_NAME_STRING_FLAGS_TYPE_ASCII;
        pOut->nameStatus = pRmApi->Control(pRmApi, pGpu->hInternalClient,
                                           pGpu->hInternalSubdevice,
                                           NV2080_CTRL_CMD_GPU_GET_NAME_STRING,
                                           &nameParams, sizeof(nameParams));
        nv_printf(0, "[eclipse-rm-trace] step8: GET_NAME_STRING -> 0x%x\n", pOut->nameStatus);
        if (pOut->nameStatus == NV_OK)
        {
            portMemCopy(pOut->name, sizeof(pOut->name) - 1,
                        nameParams.gpuNameString.ascii, sizeof(pOut->name) - 1);
        }
    }

    {
        NV2080_CTRL_GPU_GET_GID_INFO_PARAMS gidParams;
        portMemSet(&gidParams, 0, sizeof(gidParams));
        gidParams.index = 0;
        gidParams.flags = NV2080_GPU_CMD_GPU_GET_GID_FLAGS_FORMAT_ASCII;
        pOut->gidStatus = pRmApi->Control(pRmApi, pGpu->hInternalClient,
                                          pGpu->hInternalSubdevice,
                                          NV2080_CTRL_CMD_GPU_GET_GID_INFO,
                                          &gidParams, sizeof(gidParams));
        nv_printf(0, "[eclipse-rm-trace] step8: GET_GID_INFO -> 0x%x (len %u)\n",
                  pOut->gidStatus, gidParams.length);
        if (pOut->gidStatus == NV_OK)
        {
            NvU32 n = gidParams.length;
            if (n > sizeof(pOut->gid) - 1)
            {
                n = sizeof(pOut->gid) - 1;
            }
            portMemCopy(pOut->gid, n, gidParams.data, n);
            pOut->gidLength = n;
        }
    }

    {
        NV2080_CTRL_FB_GET_INFO_V2_PARAMS fbParams;
        portMemSet(&fbParams, 0, sizeof(fbParams));
        fbParams.fbInfoListSize = 3;
        fbParams.fbInfoList[0].index = NV2080_CTRL_FB_INFO_INDEX_HEAP_SIZE;
        fbParams.fbInfoList[1].index = NV2080_CTRL_FB_INFO_INDEX_HEAP_FREE;
        fbParams.fbInfoList[2].index = NV2080_CTRL_FB_INFO_INDEX_BUS_WIDTH;
        pOut->fbStatus = pRmApi->Control(pRmApi, pGpu->hInternalClient,
                                         pGpu->hInternalSubdevice,
                                         NV2080_CTRL_CMD_FB_GET_INFO_V2,
                                         &fbParams, sizeof(fbParams));
        nv_printf(0, "[eclipse-rm-trace] step8: FB_GET_INFO_V2 -> 0x%x\n", pOut->fbStatus);
        if (pOut->fbStatus == NV_OK)
        {
            pOut->heapSizeKb = fbParams.fbInfoList[0].data;
            pOut->heapFreeKb = fbParams.fbInfoList[1].data;
            pOut->busWidth   = fbParams.fbInfoList[2].data;
        }
    }

    status = NV_OK;

unlock:
    rmGpuGroupLockRelease(gpusLockedMask, GPUS_LOCK_FLAGS_NONE);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * Step-15: probe the graphics/compute (GR) engine's shader config on the
 * state-loaded GPU, over the live GSP's resource server (GSP_RM_CONTROL RPC),
 * the same read-only Control path as step-8. Uses the mask controls
 * (GR_GET_GPC_MASK, GR_GET_TPC_MASK) rather than GR_GET_INFO: the mask params
 * are flat scalars (no embedded pointer list to marshal across the RPC), so
 * this stays low-risk. Turing packs TWO SMs per TPC (Volta+ layout), so the
 * usable SM count is twice the enabled TPC count -- the first real read of the
 * shader array the compute engine will run on. Proves the GR subsystem is live
 * and queryable end-to-end; groundwork for a future real compute launch.
 */
typedef struct EclipseGrProbe
{
    NvU32 gpcMaskStatus;
    NvU32 gpcMask;
    NvU32 numGpc;
    NvU32 tpcMaskStatus; /* first non-OK per-GPC status, else NV_OK */
    NvU32 totalTpc;      /* usable SMs = 2 * totalTpc on Turing (2 SMs/TPC) */
    NvU32 perGpcTpc[8];  /* enabled TPCs per GPC index */
} EclipseGrProbe;

/* Local bit-population count (nvPopCount32 is not part of the vendored public
 * boundary we link against here). */
static NvU32 eclipse_popcount32(NvU32 v)
{
    NvU32 c = 0;
    while (v != 0)
    {
        v &= (v - 1);
        c++;
    }
    return c;
}

NV_STATUS eclipse_rm_step15(NvU32 gpuInstance, EclipseGrProbe *pOut)
{
    OBJGPU *pGpu;
    RM_API *pRmApi;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    GPU_MASK gpusLockedMask = 0;

    if (pOut == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->gpcMaskStatus = NV_ERR_NOT_READY;
    pOut->tpcMaskStatus = NV_ERR_NOT_READY;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);

    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }

    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuGroupLockAcquire(pGpu->gpuInstance, GPU_LOCK_GRP_SUBDEVICE,
                                   GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT,
                                   &gpusLockedMask);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    if (pGpu->hInternalClient == 0)
    {
        GspStaticConfigInfo *pGSCI = GPU_GET_GSP_STATIC_INFO(pGpu);
        if (pGSCI == NULL || pGSCI->hInternalClient == 0)
        {
            status = NV_ERR_INVALID_STATE;
            goto unlock;
        }
        pGpu->hInternalClient = pGSCI->hInternalClient;
        pGpu->hInternalDevice = pGSCI->hInternalDevice;
        pGpu->hInternalSubdevice = pGSCI->hInternalSubdevice;
        rmapiControlCacheSetGpuAttrForObject(pGpu->hInternalClient,
                                             pGpu->hInternalSubdevice, pGpu);
        rmapiControlCacheSetGpuAttrForObject(pGpu->hInternalClient,
                                             pGpu->hInternalDevice, pGpu);
    }

    pRmApi = GPU_GET_PHYSICAL_RMAPI(pGpu);

    {
        NV2080_CTRL_GR_GET_GPC_MASK_PARAMS gpcParams;
        portMemSet(&gpcParams, 0, sizeof(gpcParams));
        pOut->gpcMaskStatus = pRmApi->Control(pRmApi, pGpu->hInternalClient,
                                              pGpu->hInternalSubdevice,
                                              NV2080_CTRL_CMD_GR_GET_GPC_MASK,
                                              &gpcParams, sizeof(gpcParams));
        nv_printf(0, "[eclipse-rm-trace] step15: GR_GET_GPC_MASK -> 0x%x mask=0x%x\n",
                  pOut->gpcMaskStatus, gpcParams.gpcMask);
        if (pOut->gpcMaskStatus == NV_OK)
        {
            NvU32 gpcId;
            pOut->gpcMask = gpcParams.gpcMask;
            pOut->numGpc = eclipse_popcount32(gpcParams.gpcMask);
            pOut->tpcMaskStatus = NV_OK;
            for (gpcId = 0; gpcId < 8; gpcId++)
            {
                NV2080_CTRL_GR_GET_TPC_MASK_PARAMS tpcParams;
                NV_STATUS ts;
                if ((gpcParams.gpcMask & NVBIT32(gpcId)) == 0)
                {
                    continue;
                }
                portMemSet(&tpcParams, 0, sizeof(tpcParams));
                tpcParams.gpcId = gpcId;
                ts = pRmApi->Control(pRmApi, pGpu->hInternalClient,
                                     pGpu->hInternalSubdevice,
                                     NV2080_CTRL_CMD_GR_GET_TPC_MASK,
                                     &tpcParams, sizeof(tpcParams));
                nv_printf(0, "[eclipse-rm-trace] step15: GR_GET_TPC_MASK gpc=%u -> 0x%x mask=0x%x\n",
                          gpcId, ts, tpcParams.tpcMask);
                if (ts != NV_OK)
                {
                    pOut->tpcMaskStatus = ts;
                    continue;
                }
                pOut->perGpcTpc[gpcId] = eclipse_popcount32(tpcParams.tpcMask);
                pOut->totalTpc += pOut->perGpcTpc[gpcId];
            }
        }
    }

    status = NV_OK;

unlock:
    rmGpuGroupLockRelease(gpusLockedMask, GPUS_LOCK_FLAGS_NONE);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * Interrupt kernel table dump: ask the live GSP-RM for its authoritative
 * vector->engine map via NV2080_CTRL_CMD_INTERNAL_INTR_GET_KERNEL_TABLE --
 * the exact control kernel RM's intrInitInterruptTable uses on a GSP client
 * (intr.c:1044, ROUTE_TO_PHYSICAL|INTERNAL, served by GSP firmware). Each
 * entry names an engine (MC_ENGINE_IDX_*), its legacy PMC mask, and its
 * stall/nonstall vectors in the Turing+ CPU_INTR tree. This settles, from the
 * GPU's own table, which engine owns CPU vector 156 (the LEAF[4] bit28 level
 * source observed pending before the console GPU's SEC2 STARTCPU wedge) and
 * which engine drives legacy PMC_INTR_0 bit 28 (mask 0x10000000). Read-only.
 */
typedef struct EclipseIntrTableEntry
{
    NvU32 engineIdx;
    NvU32 pmcIntrMask;
    NvU32 vectorStall;
    NvU32 vectorNonStall;
} EclipseIntrTableEntry;

typedef struct EclipseIntrTable
{
    NvU32 ctrlStatus;
    NvU32 tableLen;
    EclipseIntrTableEntry entries[NV2080_CTRL_INTERNAL_INTR_MAX_TABLE_SIZE];
} EclipseIntrTable;

NV_STATUS eclipse_rm_intr_table(NvU32 gpuInstance, EclipseIntrTable *pOut)
{
    OBJGPU *pGpu;
    RM_API *pRmApi;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    GPU_MASK gpusLockedMask = 0;
    NV2080_CTRL_INTERNAL_INTR_GET_KERNEL_TABLE_PARAMS *pParams = NULL;

    if (pOut == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->ctrlStatus = NV_ERR_NOT_READY;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);

    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }

    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuGroupLockAcquire(pGpu->gpuInstance, GPU_LOCK_GRP_SUBDEVICE,
                                   GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT,
                                   &gpusLockedMask);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    if (pGpu->hInternalClient == 0)
    {
        GspStaticConfigInfo *pGSCI = GPU_GET_GSP_STATIC_INFO(pGpu);
        if (pGSCI == NULL || pGSCI->hInternalClient == 0)
        {
            status = NV_ERR_INVALID_STATE;
            goto unlock;
        }
        pGpu->hInternalClient = pGSCI->hInternalClient;
        pGpu->hInternalDevice = pGSCI->hInternalDevice;
        pGpu->hInternalSubdevice = pGSCI->hInternalSubdevice;
        rmapiControlCacheSetGpuAttrForObject(pGpu->hInternalClient,
                                             pGpu->hInternalSubdevice, pGpu);
        rmapiControlCacheSetGpuAttrForObject(pGpu->hInternalClient,
                                             pGpu->hInternalDevice, pGpu);
    }

    pRmApi = GPU_GET_PHYSICAL_RMAPI(pGpu);

    /* ~2 KiB params: heap-allocate exactly like intrInitInterruptTable does
     * (intr.c:1041, portMemAllocNonPaged) -- too big for comfort on stack. */
    pParams = portMemAllocNonPaged(sizeof(*pParams));
    if (pParams == NULL)
    {
        status = NV_ERR_NO_MEMORY;
        goto unlock;
    }
    portMemSet(pParams, 0, sizeof(*pParams));

    pOut->ctrlStatus = pRmApi->Control(pRmApi, pGpu->hInternalClient,
                                       pGpu->hInternalSubdevice,
                                       NV2080_CTRL_CMD_INTERNAL_INTR_GET_KERNEL_TABLE,
                                       pParams, sizeof(*pParams));
    nv_printf(0, "[eclipse-rm-trace] intr_table: INTR_GET_KERNEL_TABLE -> 0x%x len=%u\n",
              pOut->ctrlStatus, pParams->tableLen);
    if (pOut->ctrlStatus == NV_OK)
    {
        NvU32 i;
        NvU32 n = pParams->tableLen;
        if (n > NV2080_CTRL_INTERNAL_INTR_MAX_TABLE_SIZE)
        {
            n = NV2080_CTRL_INTERNAL_INTR_MAX_TABLE_SIZE;
        }
        pOut->tableLen = n;
        for (i = 0; i < n; i++)
        {
            pOut->entries[i].engineIdx      = pParams->table[i].engineIdx;
            pOut->entries[i].pmcIntrMask    = pParams->table[i].pmcIntrMask;
            pOut->entries[i].vectorStall    = pParams->table[i].vectorStall;
            pOut->entries[i].vectorNonStall = pParams->table[i].vectorNonStall;
        }
    }
    portMemFree(pParams);

    status = NV_OK;

unlock:
    rmGpuGroupLockRelease(gpusLockedMask, GPUS_LOCK_FLAGS_NONE);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * Step-16: the graphics/compute allocation ladder -- the first resource-
 * server allocations Eclipse makes itself (everything before this adopted
 * the GSP's internal handles). Allocates, on a state-loaded GPU:
 *
 *   NV01_ROOT client -> NV01_DEVICE_0 -> NV20_SUBDEVICE_0 ->
 *   FERMI_VASPACE_A -> KEPLER_CHANNEL_GROUP_A (TSG, engineType GRAPHICS) ->
 *   FERMI_CONTEXT_SHARE_A (SYNC subcontext)
 *
 * This is the exact front half of what any user-mode driver does to run
 * compute, and every step exercises real vendored RM machinery against the
 * live GSP (engine validation, VAS construction, TSG runlist selection,
 * subcontext/VEID bookkeeping). The recipe (rmapiGetInterface with
 * RMAPI_GPU_LOCK_INTERNAL under the API lock only, client handle generator
 * setup, clientGenResourceHandle for child handles) is transliterated from
 * channelAllocSubdevice/ceutilsConstruct (channel_utils.c/ce_utils.c) --
 * the same code that already ran successfully in THIS environment when
 * step-9's state-load constructed CeUtils. Handles are kept alive and
 * cached in statics for step-17 (GPFIFO channel + TURING_COMPUTE_A object
 * -> golden-context creation); a repeat call returns the cached result so
 * the /proc read is idempotent. On any failure the client (and thus the
 * whole child tree) is freed and the per-stage NV_STATUS pinpoints the
 * failing allocation. 0xFFFFFFFF = stage not reached.
 */
typedef struct EclipseGrAlloc
{
    NvU32 clientStatus;
    NvU32 deviceStatus;
    NvU32 subdevStatus;
    NvU32 vasStatus;
    NvU32 tsgStatus;
    NvU32 ctxshareStatus;
    NvU32 hClient;
    NvU32 hDevice;
    NvU32 hSubdevice;
    NvU32 hVas;
    NvU32 hTsg;
    NvU32 hCtxShare;
} EclipseGrAlloc;

/* How many GPUs get a ladder of their own. A desktop/workstation box tops out
 * far below this; a higher gpuInstance is refused by name rather than
 * silently sharing another card's slot (see eclipseLadderSlot). */
#define ECLIPSE_MAX_GPUS 8

static EclipseGrAlloc g_grAllocCache[ECLIPSE_MAX_GPUS];
static NvBool g_grAllocDone[ECLIPSE_MAX_GPUS];
/* The gpuInstance that owns the SINGLETON demo/bench caches: step18..step23
 * and `bench` still keep ONE result for the whole machine, so the first card
 * to run one claims them and another card is refused rather than handed that
 * card's numbers (see eclipseDemoForeignGpu).
 *
 * The ladder itself and the per-client contexts are no longer in that boat:
 * g_grAllocCache, g_grChanCache, g_ctxAlloc and the per-context client/device
 * pair are all indexed by gpuInstance, so each card builds its own RM client,
 * VA space, TSG and channel. That is what lets a 1+1 split work -- graphics
 * served by the RM on the card that scans out the console, compute on the
 * other -- instead of every client on the second card being refused. */
static NvU32 g_demoOwnerGpu = 0xFFFFFFFF;
/* VA space geometry RM actually GRANTED in step16 (the params are IN/OUT).
 * Kept out of EclipseGrAlloc so the Rust FFI struct keeps its ABI; printed on
 * every failed fixed-VA reserve so a single boot log tells an out-of-range
 * address apart from a badly-aligned one. */
static NvU64 g_vasGrantedSize[ECLIPSE_MAX_GPUS];
static NvU64 g_vasGrantedBase[ECLIPSE_MAX_GPUS];

/* Whether `gpuInstance` has a ladder slot at all. Everything per-GPU in this
 * file is a fixed array, so an instance past the end has to be refused by
 * name: sharing another card's slot is how the bugs this file documents got
 * made in the first place. */
static NvBool eclipseLadderSlot(NvU32 gpuInstance, const char *what)
{
    if (gpuInstance < ECLIPSE_MAX_GPUS)
    {
        return NV_TRUE;
    }
    nv_printf(0, "[eclipse-rm-trace] %s on gpu%u refused: ECLIPSE_MAX_GPUS is %u\n",
              what, gpuInstance, (NvU32)ECLIPSE_MAX_GPUS);
    return NV_FALSE;
}

/* Whether `gpuInstance` is a card OTHER than the one holding the singleton
 * demo/bench caches.
 *
 * Each demo step guards itself with nothing but its own `g_gr*Done`, and that
 * flag says "this step ran", never "this step ran on YOUR card". So without
 * this gate the second GPU's step18..step23 or bench cache-hits the FIRST
 * card's result and returns NV_OK with the first card's handles and numbers,
 * without the second card being touched at all. A caller cannot tell: the
 * status words all read OK. `cat /proc/gpuinit` and every `/proc/gpustepNN`
 * walk EVERY registered DRM driver, which is how step22 and step23 were
 * missed when this gate first went in, and why adding a demo step means
 * adding its gate.
 *
 * Rejecting rather than re-running, because the cache is one struct: there is
 * nowhere to put a second card's result. The first caller claims the caches
 * (the demos are operator-driven, one `cat` at a time), and is silent on its
 * own later calls -- the hot, idempotent path.
 *
 * step16, step17 and the per-client contexts do NOT come through here any
 * more: their state is per-GPU, so a second card builds its own rather than
 * being refused. */
static NvBool eclipseDemoForeignGpu(NvU32 gpuInstance, const char *step)
{
    /* A demo step reads this card's ladder slot like any other entry point,
     * so an instance with no slot is foreign here too -- and is refused
     * before it can be recorded as the owner of the demo caches. */
    if (!eclipseLadderSlot(gpuInstance, step))
    {
        return NV_TRUE;
    }
    if (g_demoOwnerGpu == 0xFFFFFFFF)
    {
        g_demoOwnerGpu = gpuInstance;
        return NV_FALSE;
    }
    if (gpuInstance == g_demoOwnerGpu)
    {
        return NV_FALSE;
    }
    nv_printf(0, "[eclipse-rm-trace] %s on gpu%u rejected (demo caches belong to gpu%u)\n",
              step, gpuInstance, g_demoOwnerGpu);
    return NV_TRUE;
}

/* Whether the step16 ladder has been built ON THIS CARD: the client/device/VAS
 * every context on it (index 0 directly, every client index through ctx_alloc)
 * is made out of. This is the real precondition for VA-space work, and it
 * is STICKY -- it survives every channel being freed, which a live-channel
 * count does not. The Rust VM_BIND path reads it instead of asking whether
 * some client happens to hold a channel right now.
 *
 * Per-card, like the ladder it reports on: each GPU builds its own, so
 * answering for the whole machine would tell a card with no ladder that it
 * has one as soon as any other card did. */
NvBool eclipse_rm_gr_ready(NvU32 gpuInstance)
{
    if (!eclipseLadderSlot(gpuInstance, "gr_ready"))
    {
        return NV_FALSE;
    }
    return g_grAllocDone[gpuInstance];
}

NV_STATUS eclipse_rm_step16(NvU32 gpuInstance, EclipseGrAlloc *pOut)
{
    OBJGPU *pGpu;
    RM_API *pRmApi;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;

    if (pOut == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    if (!eclipseLadderSlot(gpuInstance, "step16"))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    if (g_grAllocDone[gpuInstance])
    {
        portMemCopy(pOut, sizeof(*pOut), &g_grAllocCache[gpuInstance], sizeof(g_grAllocCache[gpuInstance]));
        return NV_OK;
    }
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->clientStatus   = 0xFFFFFFFF;
    pOut->deviceStatus   = 0xFFFFFFFF;
    pOut->subdevStatus   = 0xFFFFFFFF;
    pOut->vasStatus      = 0xFFFFFFFF;
    pOut->tsgStatus      = 0xFFFFFFFF;
    pOut->ctxshareStatus = 0xFFFFFFFF;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);

    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }

    /*
     * API lock ONLY, exactly like eclipse_rm_state_init: the allocation
     * path (RMAPI_GPU_LOCK_INTERNAL) acquires GPU locks itself per call --
     * this is the lock state CeUtils' own AllocWithHandle sequence ran
     * under during step-9's state-load in this environment.
     */
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pRmApi = rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL);

    /* 1. Client (RM assigns the handle). */
    pOut->hClient = NV01_NULL_OBJECT;
    pOut->clientStatus = pRmApi->AllocWithHandle(pRmApi, NV01_NULL_OBJECT,
                                                 NV01_NULL_OBJECT, NV01_NULL_OBJECT,
                                                 NV01_ROOT, &pOut->hClient,
                                                 sizeof(pOut->hClient));
    nv_printf(0, "[eclipse-rm-trace] step16: NV01_ROOT client -> 0x%x hClient=0x%x\n",
              pOut->clientStatus, pOut->hClient);
    if (pOut->clientStatus != NV_OK)
    {
        status = NV_OK; /* per-stage status carries the failure */
        goto unlock;
    }

    status = serverGetClientUnderLock(&g_resServ, pOut->hClient, &pRsClient);
    if (status != NV_OK)
    {
        goto free_client;
    }
    status = clientSetHandleGenerator(pRsClient, 1U, ~0U - 1U);
    if (status != NV_OK)
    {
        goto free_client;
    }

    /* 2. Device. */
    {
        NV0080_ALLOC_PARAMETERS params;
        portMemSet(&params, 0, sizeof(params));
        params.deviceId = gpuGetDeviceInstance(pGpu);
        params.hClientShare = pOut->hClient;
        status = clientGenResourceHandle(pRsClient, &pOut->hDevice);
        if (status != NV_OK)
        {
            goto free_client;
        }
        pOut->deviceStatus = pRmApi->AllocWithHandle(pRmApi, pOut->hClient,
                                                     pOut->hClient, pOut->hDevice,
                                                     NV01_DEVICE_0,
                                                     &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] step16: NV01_DEVICE_0 -> 0x%x hDevice=0x%x\n",
                  pOut->deviceStatus, pOut->hDevice);
        if (pOut->deviceStatus != NV_OK)
        {
            status = NV_OK;
            goto free_client;
        }
    }

    /* 3. Subdevice. */
    {
        NV2080_ALLOC_PARAMETERS params;
        portMemSet(&params, 0, sizeof(params));
        params.subDeviceId = gpumgrGetSubDeviceInstanceFromGpu(pGpu);
        status = clientGenResourceHandle(pRsClient, &pOut->hSubdevice);
        if (status != NV_OK)
        {
            goto free_client;
        }
        pOut->subdevStatus = pRmApi->AllocWithHandle(pRmApi, pOut->hClient,
                                                     pOut->hDevice, pOut->hSubdevice,
                                                     NV20_SUBDEVICE_0,
                                                     &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] step16: NV20_SUBDEVICE_0 -> 0x%x hSubdevice=0x%x\n",
                  pOut->subdevStatus, pOut->hSubdevice);
        if (pOut->subdevStatus != NV_OK)
        {
            status = NV_OK;
            goto free_client;
        }
    }

    /* 4. VA space (fresh, default geometry). */
    {
        NV_VASPACE_ALLOCATION_PARAMETERS params;
        portMemSet(&params, 0, sizeof(params));
        params.index = NV_VASPACE_ALLOCATION_INDEX_GPU_NEW;
        /* Size the VA space for the layout mesa's NVK winsys actually uses,
         * instead of taking RM's default.
         *
         * NVK splits the GPU VA range as: its own heap [4096, 1<<38), a replay
         * heap [1<<38, 1<<39), and -- per the VM_INIT it issues -- a
         * kernel-owned region [1<<39, 1<<40). Crucially it allocates from the
         * TOP of its heap DOWNWARD, so the very first bind of a fresh device
         * lands just under 1<<38 (~256 GiB), e.g. 0x3ffdf3e000. 1<<40 covers
         * all three regions. Turing+ VA space is 49-bit, so this is well
         * within what the hardware supports, and RM builds page tables lazily
         * -- a larger span costs address room, not memory.
         *
         * NOTE: sizing the VA space was NOT what made vm_bind fail. That was
         * the 64 KiB alignment RM applies to a fixed-address reserve with no
         * page-size hint -- see the long comment in eclipse_rm_vm_bind_map.
         * This stays because a VA space that does not span NVK's map would be
         * a real bug too, and the granted geometry is now printed on every
         * refused reserve so the two cases can never be confused again. */
        params.vaSize = 1ULL << 40;
        status = clientGenResourceHandle(pRsClient, &pOut->hVas);
        if (status != NV_OK)
        {
            goto free_client;
        }
        pOut->vasStatus = pRmApi->AllocWithHandle(pRmApi, pOut->hClient,
                                                  pOut->hDevice, pOut->hVas,
                                                  FERMI_VASPACE_A,
                                                  &params, sizeof(params));
        /* params.vaSize is an OUT field too: RM writes back the VA limit it
         * actually granted, which is the number that matters if a bind is
         * later refused for being out of range. */
        g_vasGrantedSize[gpuInstance] = params.vaSize;
        g_vasGrantedBase[gpuInstance] = params.vaBase;
        nv_printf(0, "[eclipse-rm-trace] step16: FERMI_VASPACE_A -> 0x%x hVas=0x%x vaSize=0x%llx vaBase=0x%llx\n",
                  pOut->vasStatus, pOut->hVas,
                  (unsigned long long)params.vaSize,
                  (unsigned long long)params.vaBase);
        if (pOut->vasStatus != NV_OK)
        {
            status = NV_OK;
            goto free_client;
        }
    }

    /* 5. TSG bound to the GRAPHICS engine -- the first GR-side allocation. */
    {
        NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS params;
        portMemSet(&params, 0, sizeof(params));
        params.hVASpace = pOut->hVas;
        params.engineType = NV2080_ENGINE_TYPE_GRAPHICS;
        status = clientGenResourceHandle(pRsClient, &pOut->hTsg);
        if (status != NV_OK)
        {
            goto free_client;
        }
        pOut->tsgStatus = pRmApi->AllocWithHandle(pRmApi, pOut->hClient,
                                                  pOut->hDevice, pOut->hTsg,
                                                  KEPLER_CHANNEL_GROUP_A,
                                                  &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] step16: KEPLER_CHANNEL_GROUP_A(GR) -> 0x%x hTsg=0x%x\n",
                  pOut->tsgStatus, pOut->hTsg);
        if (pOut->tsgStatus != NV_OK)
        {
            status = NV_OK;
            goto free_client;
        }
    }

    /* 6. Context share (SYNC subcontext / VEID 0) on the TSG. */
    {
        NV_CTXSHARE_ALLOCATION_PARAMETERS params;
        portMemSet(&params, 0, sizeof(params));
        params.hVASpace = pOut->hVas;
        params.flags = NV_CTXSHARE_ALLOCATION_FLAGS_SUBCONTEXT_SYNC;
        status = clientGenResourceHandle(pRsClient, &pOut->hCtxShare);
        if (status != NV_OK)
        {
            goto free_client;
        }
        pOut->ctxshareStatus = pRmApi->AllocWithHandle(pRmApi, pOut->hClient,
                                                       pOut->hTsg, pOut->hCtxShare,
                                                       FERMI_CONTEXT_SHARE_A,
                                                       &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] step16: FERMI_CONTEXT_SHARE_A -> 0x%x hCtxShare=0x%x\n",
                  pOut->ctxshareStatus, pOut->hCtxShare);
        if (pOut->ctxshareStatus != NV_OK)
        {
            status = NV_OK;
            goto free_client;
        }
    }

    /* Full ladder allocated: keep it alive for step-17 and cache the result,
     * in THIS card's slot. Another card's ladder is another slot, built by its
     * own call here, with its own RM client. */
    portMemCopy(&g_grAllocCache[gpuInstance], sizeof(g_grAllocCache[gpuInstance]), pOut, sizeof(*pOut));
    g_grAllocDone[gpuInstance] = NV_TRUE;
    status = NV_OK;
    goto unlock;

free_client:
    /* Freeing the client tears down the whole child tree. */
    if (pOut->hClient != NV01_NULL_OBJECT)
    {
        pRmApi->Free(pRmApi, pOut->hClient, pOut->hClient);
    }

unlock:
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * Step-17: GPFIFO channel + TURING_COMPUTE_A on the step-16 ladder -- the
 * back half of a compute-capable channel. Builds on the cached step-16
 * handles (client/device/subdevice/VAS/TSG/ctxshare, kept alive):
 *
 *   USERD (vidmem, kfifoGetUserdSizeAlign) ->
 *   64 KiB sysmem buffer (future pushbuffer + GPFIFO ring) ->
 *   64 KiB virtual alloc in OUR VA space -> Map (GPU VA) ->
 *   4 KiB sysmem error notifier ->
 *   GPFIFO channel (kfifoGetChannelClassId => TURING_CHANNEL_GPFIFO_A on
 *   TU106) allocated INSIDE the TSG with our ctxshare ->
 *   TURING_COMPUTE_A object on the channel (binds the compute class to the
 *   channel's engine context; the golden-context machinery this exercises
 *   already ran on this silicon during state-load, per the step-9 narration:
 *   kgrctxMapGlobalCtxBuffer + "Class 0xc597 allocated") ->
 *   NVA06F_CTRL_CMD_GPFIFO_SCHEDULE (bEnable=TRUE): channel on the runlist.
 *
 * Memory/USERD recipes transliterated from the in-environment-proven CeUtils
 * path (_memUtilsAllocateUserD / _memUtilsAllocateReductionSema,
 * mem_utils_gm107.c): same owner/type/attr/flags, same Alloc->Alloc->Map
 * ordering, RMAPI_GPU_LOCK_INTERNAL under the API lock only (USERD alloc
 * itself asserts GPU locks are NOT held -- our lock state exactly).
 * After this step the channel is schedulable: step-18 writes a QMD + SASS
 * kernel into the pushbuffer, bumps GP_PUT and rings the doorbell -- the
 * first Eclipse-authored compute launch. Per-stage NV_STATUS + handles
 * reported; 0xFFFFFFFF = not reached. Idempotent via cache. On a stage
 * failure the NEW handles are freed (the step-16 ladder stays alive) and
 * the failing stage pinpoints itself.
 */
typedef struct EclipseGrChannel
{
    NvU32 userdStatus;
    NvU32 bufStatus;
    NvU32 virtStatus;
    NvU32 mapStatus;
    NvU32 notifStatus;
    NvU32 chanStatus;
    NvU32 computeStatus;
    NvU32 schedStatus;
    NvU32 hUserd;
    NvU32 hPhysBuf;
    NvU32 hVirtBuf;
    NvU32 hNotifier;
    NvU32 hChannel;
    NvU32 hCompute;
    NvU32 channelClass;
    NvU32 userdSize;
    NvU64 bufGpuVA;
} EclipseGrChannel;

static EclipseGrChannel g_grChanCache[ECLIPSE_MAX_GPUS];
static NvBool g_grChanDone[ECLIPSE_MAX_GPUS];


#define ECLIPSE_CHAN_BUF_SIZE    0x10000  /* 64 KiB: pushbuffer + ring */
#define ECLIPSE_CHAN_GPFIFO_OFF  0xC000   /* ring lives at +48 KiB */
#define ECLIPSE_CHAN_GPFIFO_ENTRIES 128   /* 128 * 8B = 1 KiB */

/*
 * Un control del RM, con el cerrojo de GPU tomado SOLO para esa llamada.
 *
 * Por que hace falta: `rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL)` (rmapi.c,
 * bGpuLockInternal = NV_TRUE) no toma ni el API lock ni el de GPU: da por
 * hecho que el que llama ya tiene el de GPU de ese dispositivo. En las
 * escaleras de canal de aqui solo se tiene el API lock -- a proposito, porque
 * los constructores de canal y de TSG del RM (kernel_channel.c,
 * kernel_channel_group_api.c) toman el de GPU ellos mismos y con el ya tomado
 * fallan con NV_ERR_STATE_IN_USE: eso fue el commit f8a5d56, el GPFIFO volvio
 * 0x63 y NVK se quedo sin GPU. Asi que el cerrojo no puede envolver la
 * escalera entera.
 *
 * Pero un `Control` que acaba en el GSP si lo necesita. `rpcRmApiControl_GSP`
 * (vgpu/rpc.c) empieza por `if (!rmDeviceGpuLockIsOwner(...))`, y por ahi
 * salen las dos cosas que se ven en la maquina de Moebius:
 *
 *   - el aviso, que es la linea `NVRM: nvAssertFailedNoLog: Assertion failed:
 *     RPC locking violation - see kernel_log.txt @ rpc.c:10891` de su consola;
 *   - y, detras del aviso, un `rmGpuGroupLockAcquire(..., SAFE_LOCK_UPGRADE,
 *     ...)` A MEDIA RPC. Esa subida toma el cerrojo de GPU en un punto en el
 *     que ya se han tomado cerrojos del nucleo (el del VMAR), o sea en orden
 *     contrario al del resto del arbol, que es API lock -> GPU lock -> VMAR.
 *     Es el mismo razonamiento que ya esta escrito en `eclipse_rm_gem_alloc`,
 *     donde el arreglo fue tomarlo por delante.
 *
 * Tomarlo aqui, alrededor de la llamada y nada mas, deja las dos cosas bien:
 * el orden es siempre el del resto del arbol y la escalera sigue corriendo sin
 * el cerrojo, que es lo que f8a5d56 no podia hacer.
 *
 * `GPU_LOCK_FLAGS_SAFE_LOCK_UPGRADE` es lo que usa el propio RM en ese mismo
 * sitio: si ya se tiene, locks.c devuelve mascara 0 y no hay nada que soltar,
 * asi que la funcion es segura la tenga el que llama o no.
 */
static NV_STATUS _eclipse_rm_control_locked(RM_API *pRmApi, OBJGPU *pGpu,
                                            NvHandle hClient, NvHandle hObject,
                                            NvU32 cmd, void *pParams,
                                            NvU32 paramsSize)
{
    NvU32 gpusLockedMask = 0;
    NV_STATUS lockStatus;
    NV_STATUS status;

    lockStatus = rmGpuGroupLockAcquire(pGpu->gpuInstance, GPU_LOCK_GRP_SUBDEVICE,
                                       GPU_LOCK_FLAGS_SAFE_LOCK_UPGRADE,
                                       RM_LOCK_MODULES_RPC, &gpusLockedMask);
    if (lockStatus != NV_OK)
    {
        nv_printf(0, "[eclipse-rm-trace] control 0x%08x: gpu lock -> 0x%x\n",
                  cmd, lockStatus);
        return lockStatus;
    }

    status = pRmApi->Control(pRmApi, hClient, hObject, cmd, pParams, paramsSize);

    if (gpusLockedMask != 0)
    {
        rmGpuGroupLockRelease(gpusLockedMask, GPUS_LOCK_FLAGS_NONE);
    }
    return status;
}

NV_STATUS eclipse_rm_step17(NvU32 gpuInstance, EclipseGrChannel *pOut)
{
    OBJGPU *pGpu;
    RM_API *pRmApi;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    NvBool failed = NV_FALSE;

    if (pOut == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    if (!eclipseLadderSlot(gpuInstance, "step17"))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    if (g_grChanDone[gpuInstance])
    {
        portMemCopy(pOut, sizeof(*pOut), &g_grChanCache[gpuInstance], sizeof(g_grChanCache[gpuInstance]));
        return NV_OK;
    }
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->userdStatus   = 0xFFFFFFFF;
    pOut->bufStatus     = 0xFFFFFFFF;
    pOut->virtStatus    = 0xFFFFFFFF;
    pOut->mapStatus     = 0xFFFFFFFF;
    pOut->notifStatus   = 0xFFFFFFFF;
    pOut->chanStatus    = 0xFFFFFFFF;
    pOut->computeStatus = 0xFFFFFFFF;
    pOut->schedStatus   = 0xFFFFFFFF;

    if (!g_grAllocDone[gpuInstance])
    {
        return NV_ERR_INVALID_STATE; /* run step16 first */
    }

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    /* API lock ONLY -- do NOT add rmGpuLocksAcquire here. The RM's channel
     * and TSG constructors take the GPU lock themselves
     * (kernel_channel.c:497, kernel_channel_group_api.c), so holding it
     * already fails them with NV_ERR_STATE_IN_USE: commit f8a5d56 did that,
     * the GPFIFO channel came back 0x63, CHANNEL_ALLOC returned ENODEV and
     * NVK saw no GPU ("ZINK: failed to choose pdev").
     * Lo que SI necesita el cerrojo es cada `Control` que acaba en el GSP, y
     * por eso van por `_eclipse_rm_control_locked`: dejarselo coger al RM a
     * media RPC es la "RPC locking violation" de rpc.c y una subida de cerrojo
     * fuera de orden. Same lock state as eclipse_rm_step16. */
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pRmApi = rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL);
    status = serverGetClientUnderLock(&g_resServ, g_grAllocCache[gpuInstance].hClient, &pRsClient);
    if (status != NV_OK)
    {
        goto unlock;
    }

    /* 1. USERD in vidmem (Volta+ requires client-allocated USERD). */
    {
        NV_MEMORY_ALLOCATION_PARAMS params;
        KernelFifo *pKernelFifo = GPU_GET_KERNEL_FIFO(pGpu);
        portMemSet(&params, 0, sizeof(params));
        params.owner = HEAP_OWNER_RM_CLIENT_GENERIC;
        kfifoGetUserdSizeAlign_HAL(pKernelFifo, &pOut->userdSize, NULL);
        params.size = pOut->userdSize;
        params.type = NVOS32_TYPE_IMAGE;
        params.internalflags = NVOS32_ALLOC_INTERNAL_FLAGS_SKIP_SCRUB;
        params.attr = DRF_DEF(OS32, _ATTR, _LOCATION, _VIDMEM) |
                      DRF_DEF(OS32, _ATTR, _ALLOCATE_FROM_RESERVED_HEAP, _YES);
        params.flags = NVOS32_ALLOC_FLAGS_PERSISTENT_VIDMEM;
        status = clientGenResourceHandle(pRsClient, &pOut->hUserd);
        if (status != NV_OK) goto unlock;
        pOut->userdStatus = pRmApi->AllocWithHandle(pRmApi, g_grAllocCache[gpuInstance].hClient,
                                                    g_grAllocCache[gpuInstance].hDevice, pOut->hUserd,
                                                    NV01_MEMORY_LOCAL_USER,
                                                    &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] step17: USERD vidmem (%u B) -> 0x%x hUserd=0x%x\n",
                  pOut->userdSize, pOut->userdStatus, pOut->hUserd);
        if (pOut->userdStatus != NV_OK) { failed = NV_TRUE; goto done; }
    }

    /* 2. 64 KiB sysmem buffer (pushbuffer area + GPFIFO ring). */
    {
        NV_MEMORY_ALLOCATION_PARAMS params;
        portMemSet(&params, 0, sizeof(params));
        params.owner = HEAP_OWNER_RM_CLIENT_GENERIC;
        params.type = NVOS32_TYPE_IMAGE;
        params.size = ECLIPSE_CHAN_BUF_SIZE;
        params.attr = DRF_DEF(OS32, _ATTR, _LOCATION, _PCI);
        params.attr2 = NVOS32_ATTR2_NONE;
        status = clientGenResourceHandle(pRsClient, &pOut->hPhysBuf);
        if (status != NV_OK) goto unlock;
        pOut->bufStatus = pRmApi->AllocWithHandle(pRmApi, g_grAllocCache[gpuInstance].hClient,
                                                  g_grAllocCache[gpuInstance].hDevice, pOut->hPhysBuf,
                                                  NV01_MEMORY_SYSTEM,
                                                  &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] step17: sysmem buf 64K -> 0x%x hPhysBuf=0x%x\n",
                  pOut->bufStatus, pOut->hPhysBuf);
        if (pOut->bufStatus != NV_OK) { failed = NV_TRUE; goto done; }
    }

    /* 3. Matching virtual range in OUR VA space. */
    {
        NV_MEMORY_ALLOCATION_PARAMS params;
        portMemSet(&params, 0, sizeof(params));
        params.owner = HEAP_OWNER_RM_CLIENT_GENERIC;
        params.type = NVOS32_TYPE_IMAGE;
        params.size = ECLIPSE_CHAN_BUF_SIZE;
        params.attr = DRF_DEF(OS32, _ATTR, _LOCATION, _PCI);
        params.attr2 = NVOS32_ATTR2_NONE;
        params.flags = NVOS32_ALLOC_FLAGS_VIRTUAL;
        params.hVASpace = g_grAllocCache[gpuInstance].hVas;
        status = clientGenResourceHandle(pRsClient, &pOut->hVirtBuf);
        if (status != NV_OK) goto unlock;
        pOut->virtStatus = pRmApi->AllocWithHandle(pRmApi, g_grAllocCache[gpuInstance].hClient,
                                                   g_grAllocCache[gpuInstance].hDevice, pOut->hVirtBuf,
                                                   NV50_MEMORY_VIRTUAL,
                                                   &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] step17: virtual 64K in hVas -> 0x%x hVirtBuf=0x%x\n",
                  pOut->virtStatus, pOut->hVirtBuf);
        if (pOut->virtStatus != NV_OK) { failed = NV_TRUE; goto done; }
    }

    /* 4. Map physical into virtual: the buffer's GPU VA. */
    {
        pOut->mapStatus = eclipseRmApiMapDma(pRmApi, g_grAllocCache[gpuInstance].hClient,
                                      g_grAllocCache[gpuInstance].hDevice,
                                      pOut->hVirtBuf, pOut->hPhysBuf,
                                      0, ECLIPSE_CHAN_BUF_SIZE,
                                      NV04_MAP_MEMORY_FLAGS_NONE,
                                      &pOut->bufGpuVA);
        nv_printf(0, "[eclipse-rm-trace] step17: Map -> 0x%x GPU VA=0x%llx\n",
                  pOut->mapStatus, pOut->bufGpuVA);
        if (pOut->mapStatus != NV_OK) { failed = NV_TRUE; goto done; }
    }

    /* 5. 4 KiB sysmem error notifier. */
    {
        NV_MEMORY_ALLOCATION_PARAMS params;
        portMemSet(&params, 0, sizeof(params));
        params.owner = HEAP_OWNER_RM_CLIENT_GENERIC;
        params.type = NVOS32_TYPE_IMAGE;
        params.size = 0x1000;
        params.attr = DRF_DEF(OS32, _ATTR, _LOCATION, _PCI);
        params.attr2 = NVOS32_ATTR2_NONE;
        status = clientGenResourceHandle(pRsClient, &pOut->hNotifier);
        if (status != NV_OK) goto unlock;
        pOut->notifStatus = pRmApi->AllocWithHandle(pRmApi, g_grAllocCache[gpuInstance].hClient,
                                                    g_grAllocCache[gpuInstance].hDevice, pOut->hNotifier,
                                                    NV01_MEMORY_SYSTEM,
                                                    &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] step17: notifier 4K -> 0x%x hNotifier=0x%x\n",
                  pOut->notifStatus, pOut->hNotifier);
        if (pOut->notifStatus != NV_OK) { failed = NV_TRUE; goto done; }
    }

    /* 6. The GPFIFO channel, inside the TSG, with our context share. */
    {
        NV_CHANNEL_ALLOC_PARAMS params;
        pOut->channelClass = kfifoGetChannelClassId(pGpu, GPU_GET_KERNEL_FIFO(pGpu));
        portMemSet(&params, 0, sizeof(params));
        params.hObjectError  = pOut->hNotifier;
        params.hObjectBuffer = pOut->hPhysBuf;
        params.gpFifoOffset  = pOut->bufGpuVA + ECLIPSE_CHAN_GPFIFO_OFF;
        params.gpFifoEntries = ECLIPSE_CHAN_GPFIFO_ENTRIES;
        params.hContextShare = g_grAllocCache[gpuInstance].hCtxShare;
        /* hVASpace MUST be null when hContextShare is given: the channel
         * inherits the VAS from the context share (which carries hVas).
         * Real hardware said it verbatim: "kchannelConstruct_IMPL: Both
         * context share and vaspace handles can't be valid at the same
         * time" (NV_ERR_INVALID_ARGUMENT 0x1f). */
        params.hVASpace      = NV01_NULL_OBJECT;
        params.hUserdMemory[0] = pOut->hUserd;
        params.userdOffset[0]  = 0;
        params.engineType    = NV2080_ENGINE_TYPE_GRAPHICS;
        params.flags         = DRF_DEF(OS04, _FLAGS, _CHANNEL_SKIP_SCRUBBER, _TRUE);
        status = clientGenResourceHandle(pRsClient, &pOut->hChannel);
        if (status != NV_OK) goto unlock;
        pOut->chanStatus = pRmApi->AllocWithHandle(pRmApi, g_grAllocCache[gpuInstance].hClient,
                                                   g_grAllocCache[gpuInstance].hTsg, pOut->hChannel,
                                                   pOut->channelClass,
                                                   &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] step17: GPFIFO channel class=0x%x -> 0x%x hChannel=0x%x\n",
                  pOut->channelClass, pOut->chanStatus, pOut->hChannel);
        if (pOut->chanStatus != NV_OK) { failed = NV_TRUE; goto done; }
    }

    /* 7. TURING_COMPUTE_A on the channel (engine-context class bind). */
    {
        NV_GR_ALLOCATION_PARAMETERS params;
        portMemSet(&params, 0, sizeof(params));
        params.version = 2;
        params.size = sizeof(params);
        status = clientGenResourceHandle(pRsClient, &pOut->hCompute);
        if (status != NV_OK) goto unlock;
        pOut->computeStatus = pRmApi->AllocWithHandle(pRmApi, g_grAllocCache[gpuInstance].hClient,
                                                      pOut->hChannel, pOut->hCompute,
                                                      TURING_COMPUTE_A,
                                                      &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] step17: TURING_COMPUTE_A -> 0x%x hCompute=0x%x\n",
                  pOut->computeStatus, pOut->hCompute);
        if (pOut->computeStatus != NV_OK) { failed = NV_TRUE; goto done; }
    }

    /* 7b. TURING_A (3D) on the step17 channel too. This is the ctx-0 channel
     * that FALLBACK clients (no free ctx slot, or a rejected wrong-GPU alloc)
     * end up submitting on; without a graphics object its first 3D restore
     * would wedge FECS -- and with it, the RM maps+promotes the GRAPHICS
     * global ctx buffers for this channel as well. Fatal: same policy as
     * ctx_alloc's TURING_A step -- a silent best-effort left FECS hangs for
     * any client that fell back onto ctx 0. */
    {
        NV_GR_ALLOCATION_PARAMETERS params;
        NvU32 h3d = 0;
        NV_STATUS st3d;
        portMemSet(&params, 0, sizeof(params));
        params.version = 2;
        params.size = sizeof(params);
        st3d = clientGenResourceHandle(pRsClient, &h3d);
        if (st3d == NV_OK)
            st3d = pRmApi->AllocWithHandle(pRmApi, g_grAllocCache[gpuInstance].hClient,
                                           pOut->hChannel, h3d,
                                           TURING_A, &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] step17: TURING_A(3D) -> 0x%x h3d=0x%x\n",
                  st3d, h3d);
        if (st3d != NV_OK) { failed = NV_TRUE; goto done; }
    }

    /* 8. Put the channel on the runlist. */
    {
        NVA06F_CTRL_GPFIFO_SCHEDULE_PARAMS params;
        portMemSet(&params, 0, sizeof(params));
        params.bEnable = NV_TRUE;
        pOut->schedStatus = _eclipse_rm_control_locked(pRmApi, pGpu,
                                            g_grAllocCache[gpuInstance].hClient,
                                            pOut->hChannel,
                                            NVA06F_CTRL_CMD_GPFIFO_SCHEDULE,
                                            &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] step17: GPFIFO_SCHEDULE -> 0x%x\n",
                  pOut->schedStatus);
        if (pOut->schedStatus != NV_OK) { failed = NV_TRUE; goto done; }
    }

    portMemCopy(&g_grChanCache[gpuInstance], sizeof(g_grChanCache[gpuInstance]), pOut, sizeof(*pOut));
    g_grChanDone[gpuInstance] = NV_TRUE;
    status = NV_OK;
    goto unlock;

done:
    if (failed)
    {
        /* Free the NEW handles (reverse order); the step-16 ladder stays. */
        if (pOut->hCompute != 0)
            pRmApi->Free(pRmApi, g_grAllocCache[gpuInstance].hClient, pOut->hCompute);
        if (pOut->hChannel != 0)
            pRmApi->Free(pRmApi, g_grAllocCache[gpuInstance].hClient, pOut->hChannel);
        if (pOut->hNotifier != 0)
            pRmApi->Free(pRmApi, g_grAllocCache[gpuInstance].hClient, pOut->hNotifier);
        if (pOut->hVirtBuf != 0)
            pRmApi->Free(pRmApi, g_grAllocCache[gpuInstance].hClient, pOut->hVirtBuf);
        if (pOut->hPhysBuf != 0)
            pRmApi->Free(pRmApi, g_grAllocCache[gpuInstance].hClient, pOut->hPhysBuf);
        if (pOut->hUserd != 0)
            pRmApi->Free(pRmApi, g_grAllocCache[gpuInstance].hClient, pOut->hUserd);
    }
    status = NV_OK; /* per-stage statuses carry the failure */

unlock:
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/* ─────────────────────────────────────────────────────────────────────────
 * Multi-context (per-process) channels.
 *
 * The compositor gets context 0 through the singleton step16/step17 above,
 * which stay UNTOUCHED. A second and further process -- a GL client on
 * nouveau/NVK -- cannot share that one GPFIFO (its submissions would trample
 * the compositor's) nor that one VA space (each NVK instance assigns GPU VAs
 * from the top of its own heap, so two clients collide). eclipse_rm_ctx_alloc
 * builds an INDEPENDENT ladder per context -- its own VAS / TSG / context
 * share / USERD / channel buffer / GPFIFO channel / TURING_COMPUTE_A,
 * scheduled on the runlist -- reusing the shared {client, device, subdevice}
 * the compositor's step16 already created (g_grAllocCache[gpuInstance]). Context 0 is never
 * served here, so a fault in this path can only cost a client its
 * acceleration, never crash the compositor. Idempotent per index (a repeat
 * call returns the cached ladder). All allocations are under the API lock, so
 * they are serialized against the compositor's own RM entries.
 *
 * Sized 32 (was 8) after a real-RTX boot exhausted the slots. Contexts are
 * built lazily -- one per distinct client pid, freed on process exit
 * (eclipse_rm_ctx_free from nouveau_release_process) -- so this is a CAP, not a
 * preallocation: the g_ctxAlloc[gpuInstance] bookkeeping grows, but GPU resources are only
 * spent for contexts actually in use. A Turing runlist holds hundreds of
 * channels, so 32 is comfortable. The wider cap absorbs the labwc startup burst
 * and crash-loop respawn overlap (an old generation's teardown racing a new
 * one's context request) that filled 8 and dropped later clients to the
 * software path, where their VM_BIND collided at the shared top-of-heap VA. It
 * must not exceed 32: the per-context "wedged" latch is a u32 bitmask.
 * ───────────────────────────────────────────────────────────────────────── */
#define ECLIPSE_MAX_CTX 32

typedef struct EclipseCtxAlloc
{
    NvU32 vasStatus;
    NvU32 tsgStatus;
    NvU32 ctxshareStatus;
    NvU32 userdStatus;
    NvU32 bufStatus;
    NvU32 virtStatus;
    NvU32 mapStatus;
    NvU32 notifStatus;
    NvU32 chanStatus;
    NvU32 computeStatus;
    NvU32 schedStatus;
    NvU32 hVas;
    NvU32 hTsg;
    NvU32 hCtxShare;
    NvU32 hUserd;
    NvU32 hPhysBuf;
    NvU32 hVirtBuf;
    NvU32 hNotifier;
    NvU32 hChannel;
    NvU32 hCompute;
    NvU32 channelClass;
    NvU32 userdSize;
    NvU64 bufGpuVA;
} EclipseCtxAlloc;

static EclipseCtxAlloc g_ctxAlloc[ECLIPSE_MAX_GPUS][ECLIPSE_MAX_CTX];
static NvBool          g_ctxDone[ECLIPSE_MAX_GPUS][ECLIPSE_MAX_CTX];
/* TURING_A (3D) class object per client ctx, allocated in ctx_alloc step 10b.
 * Kept OUTSIDE EclipseCtxAlloc so the Rust FFI mirror keeps its ABI (the Rust
 * side never needs the handle). 0 = none. Freed in ctx_free / failure path. */
static NvU32           g_ctx3dObj[ECLIPSE_MAX_GPUS][ECLIPSE_MAX_CTX];
/* The RM client and device each per-process context is built under, so the
 * RM can say WHICH process holds a channel on this GPU.
 *
 * They used to be the shared pair from step16, which is allocated through
 * `rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL)` at boot: a client of
 * RS_PRIV_LEVEL_KERNEL whose ProcID is whatever osGetCurrentProcess()
 * answered then, which is 0. gpuGetProcWithObject -- the body of
 * NV2080_CTRL_CMD_GPU_GET_PIDS, which is what NVML asks for nvidia-smi's
 * "Processes" table -- walks the client list and skips exactly that:
 *
 *     if ((privLevel >= RS_PRIV_LEVEL_KERNEL) && rmclientIsAdmin(...))
 *         continue;   // Skip reporting of kernel mode and internal RM clients
 *
 * So every GPU client on NVK -- the compositor, Xwayland, every GL app --
 * held a real channel on a client the table discards by construction, and the
 * desktop was invisible to nvidia-smi while CUDA (which opens /dev/nvidiactl
 * and gets a user client of its own) was not.
 *
 * Only the CLIENT is allocated with a user-level security info; the ladder
 * under it keeps running on the internal RM_API exactly as before. The
 * privilege the RM checks for a privileged allocation comes from the call's
 * secInfo, so nothing in the ladder loses rights; what changes is
 * `cachedPrivilege` and `ProcID` on the owning client, which is what the
 * table reads. 0 = none (the context is not built, or predates this). */
static NvU32           g_ctxClient[ECLIPSE_MAX_GPUS][ECLIPSE_MAX_CTX];
static NvU32           g_ctxDevice[ECLIPSE_MAX_GPUS][ECLIPSE_MAX_CTX];

/* Security info for a per-context client: RS_PRIV_LEVEL_USER_ROOT, the same
 * level the front end gives an ioctl from a root process, and below
 * RS_PRIV_LEVEL_KERNEL so gpuGetProcWithObject reports it. Parameters are the
 * kernel's own (PARAM_LOCATION_KERNEL): this is not a user call, there is no
 * user pointer anywhere in it. clientOSInfo is NULL because no /dev/nvidiactl
 * open owns this client -- eclipse_rm_ctx_free frees it explicitly. */
static API_SECURITY_INFO _eclipse_rm_ctx_sec_info(void)
{
    API_SECURITY_INFO secInfo;
    portMemSet(&secInfo, 0, sizeof(secInfo));
    secInfo.privLevel = RS_PRIV_LEVEL_USER_ROOT;
    secInfo.paramLocation = PARAM_LOCATION_KERNEL;
    secInfo.pProcessToken = NULL;
    secInfo.gpuOsInfo = NULL;
    secInfo.clientOSInfo = NULL;
    return secInfo;
}

/* Build the client + device a per-process context hangs off. The client is
 * the one allocation that must carry the caller's identity: its ProcID comes
 * from osGetCurrentProcess(), which the Rust side has pointed at the process
 * whose DRM ioctl this is (frontend::AttributedTo). The device is an ordinary
 * internal allocation under it -- gpuGetProcWithObject needs a Device on this
 * GPU under the client (deviceGetByGpu) before it will look at its channels
 * at all. On any failure nothing is left behind. */
static NV_STATUS _eclipse_rm_ctx_client(NvU32 ctxIdx, OBJGPU *pGpu, NvU32 deviceInstance,
                                        NvU32 *phClient, NvU32 *phDevice)
{
    /* The SAME interface the rest of this file uses: the API lock is already
     * held here, so an external interface would deadlock re-taking it. Only
     * the security info differs, and `AllocWithSecInfo` is where it is
     * honoured -- the interface decides the LOCKING, the secInfo decides the
     * privilege the new client caches. */
    RM_API            *pRmApi = rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL);
    API_SECURITY_INFO  secInfo = _eclipse_rm_ctx_sec_info();
    NV0080_ALLOC_PARAMETERS devParams;
    NvU32                   hClient = NV01_NULL_OBJECT;
    NvU32                   hDevice = 0;
    RsClient               *pRsClient = NULL;
    NV_STATUS               status;

    *phClient = 0;
    *phDevice = 0;

    status = pRmApi->AllocWithSecInfo(pRmApi, NV01_NULL_OBJECT, NV01_NULL_OBJECT,
                                      &hClient, NV01_ROOT, NV_PTR_TO_NvP64(&hClient),
                                      sizeof(hClient), RMAPI_ALLOC_FLAGS_NONE,
                                      NvP64_NULL, &secInfo);
    nv_printf(0, "[eclipse-rm-trace] ctx%u: NV01_ROOT (user) -> 0x%x hClient=0x%x pid=%u\n",
              ctxIdx, status, hClient, osGetCurrentProcess());
    if (status != NV_OK)
    {
        return status;
    }

    /* Handles out of our own range, as step16 does for the shared client. */
    status = serverGetClientUnderLock(&g_resServ, hClient, &pRsClient);
    if (status == NV_OK)
    {
        status = clientSetHandleGenerator(pRsClient, 1U, ~0U - 1U);
    }
    if (status != NV_OK)
    {
        goto free_client;
    }

    portMemSet(&devParams, 0, sizeof(devParams));
    devParams.deviceId = deviceInstance;
    devParams.hClientShare = hClient;
    status = clientGenResourceHandle(pRsClient, &hDevice);
    if (status != NV_OK)
    {
        goto free_client;
    }
    status = pRmApi->AllocWithHandle(pRmApi, hClient, hClient, hDevice,
                                     NV01_DEVICE_0, &devParams, sizeof(devParams));
    nv_printf(0, "[eclipse-rm-trace] ctx%u: NV01_DEVICE_0 (user client) -> 0x%x hDevice=0x%x\n",
              ctxIdx, status, hDevice);
    if (status != NV_OK)
    {
        goto free_client;
    }

    /* NV20_SUBDEVICE_0. This client never touches it itself, and cannot do
     * without it: `kgrobjPromoteContext` -- the LAST step of allocating
     * TURING_COMPUTE_A / TURING_A on a channel -- opens with
     * `subdeviceGetByDeviceAndGpu(RES_GET_CLIENT(obj), pDevice, pGpu, ...)`,
     * which iterates the CHILDREN OF THIS DEVICE looking for a Subdevice and
     * answers NV_ERR_OBJECT_NOT_FOUND when there is none.
     *
     * Without it every per-process context died exactly there -- channel OK,
     * compute 0x57 -- so `ensure_ctx_for_pid` rejected it, the client fell
     * back to the shared context 0, got a discovery channel with no GPFIFO,
     * and its first EXEC answered ENODEV (NVK: VK_ERROR_DEVICE_LOST). Context
     * 0 was the only one that ever worked because step16's shared client has
     * had a subdevice from the start. */
    {
        NV2080_ALLOC_PARAMETERS subParams;
        NvU32                   hSubdevice = 0;

        portMemSet(&subParams, 0, sizeof(subParams));
        subParams.subDeviceId = gpumgrGetSubDeviceInstanceFromGpu(pGpu);
        status = clientGenResourceHandle(pRsClient, &hSubdevice);
        if (status != NV_OK)
        {
            goto free_client;
        }
        status = pRmApi->AllocWithHandle(pRmApi, hClient, hDevice, hSubdevice,
                                         NV20_SUBDEVICE_0, &subParams, sizeof(subParams));
        nv_printf(0, "[eclipse-rm-trace] ctx%u: NV20_SUBDEVICE_0 (user client) -> 0x%x hSubdevice=0x%x\n",
                  ctxIdx, status, hSubdevice);
        if (status != NV_OK)
        {
            goto free_client;
        }
    }

    *phClient = hClient;
    *phDevice = hDevice;
    return NV_OK;

free_client:
    pRmApi->Free(pRmApi, hClient, hClient);
    return status;
}
/* Cross-ctx fence semaphore mappings: consumer VAS VA of producer's channel
 * sysmem fence page. Indexed [consumer][producer]. Cleared in ctx_free /
 * ctx0_reset when either endpoint is torn down. */
static NvU64           g_peerFenceVa[ECLIPSE_MAX_GPUS][ECLIPSE_MAX_CTX][ECLIPSE_MAX_CTX];
static NvU32           g_peerFenceHVirt[ECLIPSE_MAX_GPUS][ECLIPSE_MAX_CTX][ECLIPSE_MAX_CTX];
/* The consumer client's own dup of the producer's fence page. A cross-ctx
 * mapping is no longer a mapping inside one client: the producer's sysmem
 * lives under the producer's client, so the consumer gets a duped handle to
 * it (kernel dup privilege, below) and maps THAT. Zero when both endpoints
 * share a client, which is still the case whenever ctx0 is one of them. */
static NvU32           g_peerFenceDup[ECLIPSE_MAX_GPUS][ECLIPSE_MAX_CTX][ECLIPSE_MAX_CTX];

/* The client/device a context's objects hang off. ctx0 (the compositor's
 * singleton, built by step16/step17) still lives on the shared ladder client;
 * every other context owns the pair _eclipse_rm_ctx_client made for it. A
 * context whose client allocation failed falls back to the shared pair too,
 * so a partially-built context is still freeable. */
static void _eclipse_rm_ctx_handles(NvU32 gpuInstance, NvU32 ctxIdx, NvU32 *phClient, NvU32 *phDevice)
{
    if (ctxIdx != 0 && ctxIdx < ECLIPSE_MAX_CTX && g_ctxClient[gpuInstance][ctxIdx] != 0)
    {
        *phClient = g_ctxClient[gpuInstance][ctxIdx];
        *phDevice = g_ctxDevice[gpuInstance][ctxIdx];
    }
    else
    {
        *phClient = g_grAllocCache[gpuInstance].hClient;
        *phDevice = g_grAllocCache[gpuInstance].hDevice;
    }
}

/*
 * VRAM GEM objects the CPU reaches through BAR1, the way nouveau and
 * nvidia-drm map a buffer that lives in VRAM (eclipse_rm_gem_map_bar1).
 *
 * BAR1 is a virtual aperture on Turing: an address in it is a BAR1 VA the
 * RM maps onto VRAM pages, not VRAM offset + BAR1 base. So each object gets
 * its own mapping from kbusMapFbApertureSingle, and it has to be given back
 * before the memory goes (eclipse_rm_gem_free), because BAR1 is only
 * 256 MiB and an unmapped VA left behind would point at whatever VRAM is
 * allocated there next.
 *
 * The table is also how the copy engine tells such an object from host RAM:
 * a present that names one by its host address (bar1 base + VA) is copied
 * as LOCAL_FB at its VRAM offset (eclipse_rm_ce_blit_p2p_2d), not read back
 * over PCIe from the card's own BAR1. Read and written under the API lock.
 */
#define ECLIPSE_GEM_BAR1_SLOTS 512

typedef struct
{
    NvU32 gpuInstance;
    NvU32 hClient;
    NvU32 hMemory;     /* 0: free slot */
    NvU32 bPhysical;   /* BAR1 in physical mode: nothing to unmap */
    NvU64 aperOffset;  /* BAR1 VA (or VRAM offset when bPhysical) */
    NvU64 length;
    NvU64 hostPa;      /* gpumgrGetGpuPhysFbAddr + aperOffset */
    MEMORY_DESCRIPTOR *pMemDesc;
} EclipseGemBar1Slot;

static EclipseGemBar1Slot g_gemBar1[ECLIPSE_GEM_BAR1_SLOTS];
static NvU64 g_gemBar1Bytes[ECLIPSE_MAX_GPUS];

/* The slot whose host range holds [hostPa, hostPa + extent), and the offset
 * of hostPa inside it. NULL when the range is not (wholly) one object's. */
static EclipseGemBar1Slot *_eclipse_gem_bar1_find(NvU64 hostPa, NvU64 extent, NvU64 *pDelta)
{
    NvU32 i;

    for (i = 0; i < ECLIPSE_GEM_BAR1_SLOTS; i++)
    {
        EclipseGemBar1Slot *s = &g_gemBar1[i];
        if (s->hMemory == 0 || hostPa < s->hostPa || hostPa - s->hostPa >= s->length)
            continue;
        if (extent > s->length - (hostPa - s->hostPa))
            return NULL;
        *pDelta = hostPa - s->hostPa;
        return s;
    }
    return NULL;
}

/* Give back one object's BAR1 mapping. Needs the API lock and this GPU's
 * lock (the unmap rewrites BAR1 PTEs and invalidates the BAR1 TLB). */
static void _eclipse_gem_bar1_release_slot(OBJGPU *pGpu, EclipseGemBar1Slot *s)
{
    NV_STATUS status = NV_OK;

    if (!s->bPhysical)
    {
        status = kbusUnmapFbApertureSingle(pGpu, GPU_GET_KERNEL_BUS(pGpu), s->pMemDesc,
                                           s->aperOffset, s->length,
                                           BUS_MAP_FB_FLAGS_MAP_UNICAST);
    }
    nv_printf(0, "[eclipse-rm-trace] gem_bar1: unmap hMemory=0x%x BAR1 0x%llx+0x%llx -> 0x%x\n",
              s->hMemory, s->aperOffset, s->length, status);
    if (s->gpuInstance < ECLIPSE_MAX_GPUS && g_gemBar1Bytes[s->gpuInstance] >= s->length)
        g_gemBar1Bytes[s->gpuInstance] -= s->length;
    portMemSet(s, 0, sizeof(*s));
}

/* Every mapping of hMemory (0: of any object) in hClient on this GPU. */
static void _eclipse_gem_bar1_release(OBJGPU *pGpu, NvU32 gpuInstance, NvU32 hClient,
                                      NvU32 hMemory)
{
    NvU32 i;

    for (i = 0; i < ECLIPSE_GEM_BAR1_SLOTS; i++)
    {
        EclipseGemBar1Slot *s = &g_gemBar1[i];
        if (s->hMemory != 0 && s->gpuInstance == gpuInstance && s->hClient == hClient &&
            (hMemory == 0 || s->hMemory == hMemory))
        {
            _eclipse_gem_bar1_release_slot(pGpu, s);
        }
    }
}

static NvBool _eclipse_gem_bar1_any(NvU32 gpuInstance, NvU32 hClient)
{
    NvU32 i;

    for (i = 0; i < ECLIPSE_GEM_BAR1_SLOTS; i++)
    {
        if (g_gemBar1[i].hMemory != 0 && g_gemBar1[i].gpuInstance == gpuInstance &&
            g_gemBar1[i].hClient == hClient)
            return NV_TRUE;
    }
    return NV_FALSE;
}

/* The RM client a context's GEM handles live in, for a kernel client that
 * dups one into its own (nvkms flipping to a compositor's buffer: see
 * eclipse_kms_import_surface). Only reads the context tables. */
NV_STATUS eclipse_rm_gem_client(NvU32 gpuInstance, NvU32 ctxIdx, NvU32 *phClient)
{
    NvU32 hDevice = 0;

    if (phClient == NULL)
        return NV_ERR_INVALID_ARGUMENT;
    *phClient = 0;
    if (gpuInstance >= ECLIPSE_MAX_GPUS || ctxIdx >= ECLIPSE_MAX_CTX ||
        !g_grAllocDone[gpuInstance])
        return NV_ERR_INVALID_STATE;
    _eclipse_rm_ctx_handles(gpuInstance, ctxIdx, phClient, &hDevice);
    return *phClient != 0 ? NV_OK : NV_ERR_INVALID_STATE;
}

/* Drop one (consumer, producer) fence mapping. Everything freed here belongs
 * to the CONSUMER's client: the virtual allocation that carries the mapping,
 * and the dup through which that client reaches the producer's page. Freeing
 * the dup drops a reference, never the page itself -- the producer's own
 * handle keeps it alive. Idempotent. */
static void _eclipse_rm_peer_fence_drop(RM_API *pRmApi, NvU32 gpuInstance, NvU32 consumerCtx, NvU32 producerCtx)
{
    NvU32 hClient = 0, hDevice = 0;

    if (g_peerFenceHVirt[gpuInstance][consumerCtx][producerCtx] == 0 &&
        g_peerFenceDup[gpuInstance][consumerCtx][producerCtx] == 0)
    {
        g_peerFenceVa[gpuInstance][consumerCtx][producerCtx] = 0;
        return;
    }
    _eclipse_rm_ctx_handles(gpuInstance, consumerCtx, &hClient, &hDevice);
    if (g_peerFenceHVirt[gpuInstance][consumerCtx][producerCtx] != 0)
    {
        pRmApi->Free(pRmApi, hClient, g_peerFenceHVirt[gpuInstance][consumerCtx][producerCtx]);
        g_peerFenceHVirt[gpuInstance][consumerCtx][producerCtx] = 0;
    }
    if (g_peerFenceDup[gpuInstance][consumerCtx][producerCtx] != 0)
    {
        pRmApi->Free(pRmApi, hClient, g_peerFenceDup[gpuInstance][consumerCtx][producerCtx]);
        g_peerFenceDup[gpuInstance][consumerCtx][producerCtx] = 0;
    }
    g_peerFenceVa[gpuInstance][consumerCtx][producerCtx] = 0;
}

NV_STATUS eclipse_rm_ctx_alloc(NvU32 gpuInstance, NvU32 ctxIdx, EclipseCtxAlloc *pOut)
{
    OBJGPU *pGpu;
    RM_API *pRmApi;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    NvBool failed = NV_FALSE;
    NvU32 hCtxClient = 0;
    NvU32 hCtxDevice = 0;

    if (pOut == NULL || ctxIdx == 0 || ctxIdx >= ECLIPSE_MAX_CTX)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    /* The cache below is this card's own: `g_ctxDone[gpuInstance][ctxIdx]`.
     * It used to be `g_ctxDone[ctxIdx]` for the whole machine, and the second
     * GPU then cache-hit the FIRST GPU's live context for the same idx (the
     * Rust registries are per-GPU, so both cards hand out the same idx range),
     * which had two unrelated clients sharing one channel and VA space. The
     * gate that stopped that by refusing every non-owner card is gone with the
     * sharing: each card has its own slot, so each builds its own context. */
    if (!eclipseLadderSlot(gpuInstance, "ctx_alloc"))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    if (g_ctxDone[gpuInstance][ctxIdx])
    {
        portMemCopy(pOut, sizeof(*pOut), &g_ctxAlloc[gpuInstance][ctxIdx], sizeof(g_ctxAlloc[gpuInstance][ctxIdx]));
        return NV_OK;
    }
    /* No ladder precondition. That comment used to be true: this context was
     * built on step16's shared client/device/subdevice. Since the per-process
     * client landed it is not -- everything below hangs off
     * `_eclipse_rm_ctx_client`'s OWN NV01_ROOT / NV01_DEVICE_0 / NV20_SUBDEVICE_0
     * (which is the whole point: a context filed under the caller's pid is the
     * one `gpuGetProcWithObject` can name, so the process shows up in
     * nvidia-smi), and `g_grAllocCache` is not read once in this function.
     *
     * Keeping the stale guard cost exactly what it was meant to protect: on
     * the console GPU the ladder is built after the desktop is up, so every
     * client that started before it -- the compositor first of all -- was
     * refused its own context, fell back to the shared context 0, and from
     * there could never appear in the process table. `gspRmInitialized` is
     * still checked below, and that is the real precondition: a card whose
     * GSP is not up cannot serve anybody, ladder or no ladder.
     */

    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->vasStatus = pOut->tsgStatus = pOut->ctxshareStatus = 0xFFFFFFFF;
    pOut->userdStatus = pOut->bufStatus = pOut->virtStatus = pOut->mapStatus = 0xFFFFFFFF;
    pOut->notifStatus = pOut->chanStatus = pOut->computeStatus = pOut->schedStatus = 0xFFFFFFFF;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    /* API lock ONLY; see eclipse_rm_step17 for why not the GPU lock. Los
     * controles que van al GSP lo toman por su cuenta
     * (`_eclipse_rm_control_locked`). */
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pRmApi = rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL);
    /* This context's OWN client and device, filed under the pid of the
     * process whose DRM ioctl this is, so nvidia-smi can name it. Everything
     * below hangs off these instead of the shared step-16 pair; see
     * `_eclipse_rm_ctx_client` for why that pair could never be reported. */
    status = _eclipse_rm_ctx_client(ctxIdx, pGpu, gpuGetDeviceInstance(pGpu),
                                    &g_ctxClient[gpuInstance][ctxIdx], &g_ctxDevice[gpuInstance][ctxIdx]);
    if (status != NV_OK)
    {
        goto unlock;
    }
    hCtxClient = g_ctxClient[gpuInstance][ctxIdx];
    hCtxDevice = g_ctxDevice[gpuInstance][ctxIdx];
    status = serverGetClientUnderLock(&g_resServ, hCtxClient, &pRsClient);
    if (status != NV_OK)
    {
        goto free_ctx_client;
    }

    /* 1. Per-context VA space (fresh, same 1<<40 geometry as step16). */
    {
        NV_VASPACE_ALLOCATION_PARAMETERS params;
        portMemSet(&params, 0, sizeof(params));
        params.index = NV_VASPACE_ALLOCATION_INDEX_GPU_NEW;
        params.vaSize = 1ULL << 40;
        status = clientGenResourceHandle(pRsClient, &pOut->hVas);
        if (status != NV_OK) goto free_ctx_client;
        pOut->vasStatus = pRmApi->AllocWithHandle(pRmApi, hCtxClient,
                                                  hCtxDevice, pOut->hVas,
                                                  FERMI_VASPACE_A, &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] ctx%u: FERMI_VASPACE_A -> 0x%x hVas=0x%x\n",
                  ctxIdx, pOut->vasStatus, pOut->hVas);
        if (pOut->vasStatus != NV_OK) { failed = NV_TRUE; goto done; }
    }

    /* 2. Per-context TSG bound to the GRAPHICS engine. */
    {
        NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS params;
        portMemSet(&params, 0, sizeof(params));
        params.hVASpace = pOut->hVas;
        params.engineType = NV2080_ENGINE_TYPE_GRAPHICS;
        status = clientGenResourceHandle(pRsClient, &pOut->hTsg);
        if (status != NV_OK) goto free_ctx_client;
        pOut->tsgStatus = pRmApi->AllocWithHandle(pRmApi, hCtxClient,
                                                  hCtxDevice, pOut->hTsg,
                                                  KEPLER_CHANNEL_GROUP_A, &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] ctx%u: KEPLER_CHANNEL_GROUP_A -> 0x%x hTsg=0x%x\n",
                  ctxIdx, pOut->tsgStatus, pOut->hTsg);
        if (pOut->tsgStatus != NV_OK) { failed = NV_TRUE; goto done; }
    }

    /* 3. Per-context context share (SYNC subcontext) on the TSG. */
    {
        NV_CTXSHARE_ALLOCATION_PARAMETERS params;
        portMemSet(&params, 0, sizeof(params));
        params.hVASpace = pOut->hVas;
        params.flags = NV_CTXSHARE_ALLOCATION_FLAGS_SUBCONTEXT_SYNC;
        status = clientGenResourceHandle(pRsClient, &pOut->hCtxShare);
        if (status != NV_OK) goto free_ctx_client;
        pOut->ctxshareStatus = pRmApi->AllocWithHandle(pRmApi, hCtxClient,
                                                       pOut->hTsg, pOut->hCtxShare,
                                                       FERMI_CONTEXT_SHARE_A, &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] ctx%u: FERMI_CONTEXT_SHARE_A -> 0x%x hCtxShare=0x%x\n",
                  ctxIdx, pOut->ctxshareStatus, pOut->hCtxShare);
        if (pOut->ctxshareStatus != NV_OK) { failed = NV_TRUE; goto done; }
    }

    /* 4. USERD in vidmem. */
    {
        NV_MEMORY_ALLOCATION_PARAMS params;
        KernelFifo *pKernelFifo = GPU_GET_KERNEL_FIFO(pGpu);
        portMemSet(&params, 0, sizeof(params));
        params.owner = HEAP_OWNER_RM_CLIENT_GENERIC;
        kfifoGetUserdSizeAlign_HAL(pKernelFifo, &pOut->userdSize, NULL);
        params.size = pOut->userdSize;
        params.type = NVOS32_TYPE_IMAGE;
        params.internalflags = NVOS32_ALLOC_INTERNAL_FLAGS_SKIP_SCRUB;
        params.attr = DRF_DEF(OS32, _ATTR, _LOCATION, _VIDMEM) |
                      DRF_DEF(OS32, _ATTR, _ALLOCATE_FROM_RESERVED_HEAP, _YES);
        params.flags = NVOS32_ALLOC_FLAGS_PERSISTENT_VIDMEM;
        status = clientGenResourceHandle(pRsClient, &pOut->hUserd);
        if (status != NV_OK) goto free_ctx_client;
        pOut->userdStatus = pRmApi->AllocWithHandle(pRmApi, hCtxClient,
                                                    hCtxDevice, pOut->hUserd,
                                                    NV01_MEMORY_LOCAL_USER, &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] ctx%u: USERD (%u B) -> 0x%x hUserd=0x%x\n",
                  ctxIdx, pOut->userdSize, pOut->userdStatus, pOut->hUserd);
        if (pOut->userdStatus != NV_OK) { failed = NV_TRUE; goto done; }
    }

    /* 5. 64 KiB sysmem buffer (pushbuffer area + GPFIFO ring). */
    {
        NV_MEMORY_ALLOCATION_PARAMS params;
        portMemSet(&params, 0, sizeof(params));
        params.owner = HEAP_OWNER_RM_CLIENT_GENERIC;
        params.type = NVOS32_TYPE_IMAGE;
        params.size = ECLIPSE_CHAN_BUF_SIZE;
        params.attr = DRF_DEF(OS32, _ATTR, _LOCATION, _PCI);
        params.attr2 = NVOS32_ATTR2_NONE;
        status = clientGenResourceHandle(pRsClient, &pOut->hPhysBuf);
        if (status != NV_OK) goto free_ctx_client;
        pOut->bufStatus = pRmApi->AllocWithHandle(pRmApi, hCtxClient,
                                                  hCtxDevice, pOut->hPhysBuf,
                                                  NV01_MEMORY_SYSTEM, &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] ctx%u: sysmem buf 64K -> 0x%x hPhysBuf=0x%x\n",
                  ctxIdx, pOut->bufStatus, pOut->hPhysBuf);
        if (pOut->bufStatus != NV_OK) { failed = NV_TRUE; goto done; }
    }

    /* 6. Matching virtual range in the ctx VA space. */
    {
        NV_MEMORY_ALLOCATION_PARAMS params;
        portMemSet(&params, 0, sizeof(params));
        params.owner = HEAP_OWNER_RM_CLIENT_GENERIC;
        params.type = NVOS32_TYPE_IMAGE;
        params.size = ECLIPSE_CHAN_BUF_SIZE;
        params.attr = DRF_DEF(OS32, _ATTR, _LOCATION, _PCI);
        params.attr2 = NVOS32_ATTR2_NONE;
        params.flags = NVOS32_ALLOC_FLAGS_VIRTUAL;
        params.hVASpace = pOut->hVas;
        status = clientGenResourceHandle(pRsClient, &pOut->hVirtBuf);
        if (status != NV_OK) goto free_ctx_client;
        pOut->virtStatus = pRmApi->AllocWithHandle(pRmApi, hCtxClient,
                                                   hCtxDevice, pOut->hVirtBuf,
                                                   NV50_MEMORY_VIRTUAL, &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] ctx%u: virtual 64K -> 0x%x hVirtBuf=0x%x\n",
                  ctxIdx, pOut->virtStatus, pOut->hVirtBuf);
        if (pOut->virtStatus != NV_OK) { failed = NV_TRUE; goto done; }
    }

    /* 7. Map physical into virtual: the channel buffer's GPU VA. */
    {
        pOut->mapStatus = eclipseRmApiMapDma(pRmApi, hCtxClient, hCtxDevice,
                                      pOut->hVirtBuf, pOut->hPhysBuf, 0, ECLIPSE_CHAN_BUF_SIZE,
                                      NV04_MAP_MEMORY_FLAGS_NONE, &pOut->bufGpuVA);
        nv_printf(0, "[eclipse-rm-trace] ctx%u: Map -> 0x%x GPU VA=0x%llx\n",
                  ctxIdx, pOut->mapStatus, (unsigned long long)pOut->bufGpuVA);
        if (pOut->mapStatus != NV_OK) { failed = NV_TRUE; goto done; }
    }

    /* 8. 4 KiB sysmem error notifier. */
    {
        NV_MEMORY_ALLOCATION_PARAMS params;
        portMemSet(&params, 0, sizeof(params));
        params.owner = HEAP_OWNER_RM_CLIENT_GENERIC;
        params.type = NVOS32_TYPE_IMAGE;
        params.size = 0x1000;
        params.attr = DRF_DEF(OS32, _ATTR, _LOCATION, _PCI);
        params.attr2 = NVOS32_ATTR2_NONE;
        status = clientGenResourceHandle(pRsClient, &pOut->hNotifier);
        if (status != NV_OK) goto free_ctx_client;
        pOut->notifStatus = pRmApi->AllocWithHandle(pRmApi, hCtxClient,
                                                    hCtxDevice, pOut->hNotifier,
                                                    NV01_MEMORY_SYSTEM, &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] ctx%u: notifier 4K -> 0x%x hNotifier=0x%x\n",
                  ctxIdx, pOut->notifStatus, pOut->hNotifier);
        if (pOut->notifStatus != NV_OK) { failed = NV_TRUE; goto done; }
    }

    /* 9. The GPFIFO channel, inside the ctx TSG, with the ctx context share. */
    {
        NV_CHANNEL_ALLOC_PARAMS params;
        pOut->channelClass = kfifoGetChannelClassId(pGpu, GPU_GET_KERNEL_FIFO(pGpu));
        portMemSet(&params, 0, sizeof(params));
        params.hObjectError  = pOut->hNotifier;
        params.hObjectBuffer = pOut->hPhysBuf;
        params.gpFifoOffset  = pOut->bufGpuVA + ECLIPSE_CHAN_GPFIFO_OFF;
        params.gpFifoEntries = ECLIPSE_CHAN_GPFIFO_ENTRIES;
        params.hContextShare = pOut->hCtxShare;
        /* hVASpace MUST be null when hContextShare is given (RM enforces it). */
        params.hVASpace      = NV01_NULL_OBJECT;
        params.hUserdMemory[0] = pOut->hUserd;
        params.userdOffset[0]  = 0;
        params.engineType    = NV2080_ENGINE_TYPE_GRAPHICS;
        params.flags         = DRF_DEF(OS04, _FLAGS, _CHANNEL_SKIP_SCRUBBER, _TRUE);
        status = clientGenResourceHandle(pRsClient, &pOut->hChannel);
        if (status != NV_OK) goto free_ctx_client;
        pOut->chanStatus = pRmApi->AllocWithHandle(pRmApi, hCtxClient,
                                                   pOut->hTsg, pOut->hChannel,
                                                   pOut->channelClass, &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] ctx%u: GPFIFO channel class=0x%x -> 0x%x hChannel=0x%x\n",
                  ctxIdx, pOut->channelClass, pOut->chanStatus, pOut->hChannel);
        if (pOut->chanStatus != NV_OK) { failed = NV_TRUE; goto done; }
    }

    /* 10. TURING_COMPUTE_A on the channel. */
    {
        NV_GR_ALLOCATION_PARAMETERS params;
        portMemSet(&params, 0, sizeof(params));
        params.version = 2;
        params.size = sizeof(params);
        status = clientGenResourceHandle(pRsClient, &pOut->hCompute);
        if (status != NV_OK) goto free_ctx_client;
        pOut->computeStatus = pRmApi->AllocWithHandle(pRmApi, hCtxClient,
                                                      pOut->hChannel, pOut->hCompute,
                                                      TURING_COMPUTE_A, &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] ctx%u: TURING_COMPUTE_A -> 0x%x hCompute=0x%x\n",
                  ctxIdx, pOut->computeStatus, pOut->hCompute);
        if (pOut->computeStatus != NV_OK) { failed = NV_TRUE; goto done; }
    }

    /* 10b. TURING_A (3D) on the channel. Without a graphics class object the
     * RM never builds the GR engine context for this channel, so any graphics
     * SET_OBJECT -- ctx_prime's 3D stage, or Mesa's first draw on a channel
     * whose 0xc597 NVIF NEW came later -- context-switches into nothing and
     * wedges FECS mid-RESTORE (observed on real TU106: prime went TIMEOUT on
     * the 3D stage and every client died at vkCreateDevice). Allocating the
     * object here makes the RM/GSP build the graphics engine context up
     * front; NVK's own later 0xc597 NVIF NEW coexists fine (multiple objects
     * of one class on a channel are allowed). The AllocWithHandle status is
     * traced: the FIRST 3D object of the boot is also where GSP creates its
     * graphics golden image, so a slow or failing alloc HERE names that. */
    {
        NV_GR_ALLOCATION_PARAMETERS params;
        NvU32 h3d = 0;
        portMemSet(&params, 0, sizeof(params));
        params.version = 2;
        params.size = sizeof(params);
        status = clientGenResourceHandle(pRsClient, &h3d);
        if (status != NV_OK) goto free_ctx_client;
        status = pRmApi->AllocWithHandle(pRmApi, hCtxClient,
                                         pOut->hChannel, h3d,
                                         TURING_A, &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] ctx%u: TURING_A(3D) -> 0x%x h3d=0x%x\n",
                  ctxIdx, status, h3d);
        if (status != NV_OK) { failed = NV_TRUE; goto done; }
        g_ctx3dObj[gpuInstance][ctxIdx] = h3d;
    }

    /* 11. Put the channel on the runlist. */
    {
        NVA06F_CTRL_GPFIFO_SCHEDULE_PARAMS params;
        portMemSet(&params, 0, sizeof(params));
        params.bEnable = NV_TRUE;
        pOut->schedStatus = _eclipse_rm_control_locked(pRmApi, pGpu, hCtxClient, pOut->hChannel,
                                            NVA06F_CTRL_CMD_GPFIFO_SCHEDULE, &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] ctx%u: GPFIFO_SCHEDULE -> 0x%x\n", ctxIdx, pOut->schedStatus);
        if (pOut->schedStatus != NV_OK) { failed = NV_TRUE; goto done; }
    }

    /* Full per-context ladder allocated: keep it alive and cache it. */
    portMemCopy(&g_ctxAlloc[gpuInstance][ctxIdx], sizeof(g_ctxAlloc[gpuInstance][ctxIdx]), pOut, sizeof(*pOut));
    g_ctxDone[gpuInstance][ctxIdx] = NV_TRUE;
    status = NV_OK;
    goto unlock;

done:
    /* A stage failed: `pOut`'s per-stage status says which, and the call
     * itself is NV_OK, as it always was. The whole ladder is this context's
     * own client now, so freeing that client frees every handle under it in
     * dependency order -- the unwind this used to do by hand, done by the
     * RM. The shared step-16 ladder is untouched either way. */
    g_ctx3dObj[gpuInstance][ctxIdx] = 0;
    status = NV_OK;
    if (failed)
    {
        goto free_ctx_client;
    }
    goto unlock;

free_ctx_client:
    if (hCtxClient != 0)
    {
        pRmApi->Free(pRmApi, hCtxClient, hCtxClient);
    }
    g_ctxClient[gpuInstance][ctxIdx] = 0;
    g_ctxDevice[gpuInstance][ctxIdx] = 0;

unlock:
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * Free a per-process context built by eclipse_rm_ctx_alloc and clear its cache
 * slot, so the index can be rebuilt fresh for the next client. Called on the
 * owning process's exit: without it a re-launched client would reuse the cached
 * (possibly RC-wedged) context, and the ECLIPSE_MAX_CTX slots would leak one per
 * launch. Frees the NEW handles in reverse dependency order (child before
 * parent) and then the context's OWN client, which is what takes the device
 * with it; the shared step-16 ladder (client/device/subdevice) stays. ctxIdx 0
 * (the compositor's singleton) is never freed here. Idempotent: a no-op if the
 * index was never allocated. Same lock discipline as eclipse_rm_ctx_alloc.
 */
NV_STATUS eclipse_rm_ctx_free(NvU32 gpuInstance, NvU32 ctxIdx)
{
    OBJGPU *pGpu;
    RM_API *pRmApi;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    EclipseCtxAlloc *pCtx;
    NvU32 hCtxClient = 0;
    NvU32 hCtxDevice = 0;

    if (ctxIdx == 0 || ctxIdx >= ECLIPSE_MAX_CTX)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    /* A free goes to this card's own slot, so it can no longer destroy a LIVE
     * context out from under another card's client; the owner gate that
     * prevented that is gone with the sharing it protected. */
    if (!eclipseLadderSlot(gpuInstance, "ctx_free"))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    if (!g_ctxDone[gpuInstance][ctxIdx])
    {
        return NV_OK; /* nothing allocated at this index */
    }

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    /* API lock ONLY; see eclipse_rm_step17 for why not the GPU lock. Los
     * controles que van al GSP lo toman por su cuenta
     * (`_eclipse_rm_control_locked`). */
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pRmApi = rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL);

    pCtx = &g_ctxAlloc[gpuInstance][ctxIdx];
    _eclipse_rm_ctx_handles(gpuInstance, ctxIdx, &hCtxClient, &hCtxDevice);
    (void)hCtxDevice;
    /* Deschedule before freeing: on a wedged channel this avoids freeing while
     * it is still considered runnable on the runlist. */
    if (pCtx->hChannel != 0)
    {
        NVA06F_CTRL_GPFIFO_SCHEDULE_PARAMS sched;
        portMemSet(&sched, 0, sizeof(sched));
        sched.bEnable = NV_FALSE;
        (void)_eclipse_rm_control_locked(pRmApi, pGpu, hCtxClient, pCtx->hChannel,
                              NVA06F_CTRL_CMD_GPFIFO_SCHEDULE, &sched, sizeof(sched));
    }
    /*
     * Drop peer-fence mappings that involve this ctx, BEFORE anything of its
     * own goes away. The two directions are not symmetric any more:
     *
     *  - as PRODUCER (`[i][ctxIdx]`), the mapping and the dup live in the
     *    OTHER context's client, which survives us. Nobody else will ever
     *    free them, so they have to be freed here, and they have to be freed
     *    while our page is still around for the mapping to be unwound
     *    against.
     *  - as CONSUMER (`[ctxIdx][i]`), they live in OUR client, so freeing the
     *    client at the end takes them. Freeing them explicitly first is still
     *    the right order (child before parent) and keeps the arrays honest if
     *    the client free is the one that fails.
     */
    {
        NvU32 i;
        for (i = 0; i < ECLIPSE_MAX_CTX; i++)
        {
            _eclipse_rm_peer_fence_drop(pRmApi, gpuInstance, i, ctxIdx);
            _eclipse_rm_peer_fence_drop(pRmApi, gpuInstance, ctxIdx, i);
        }
    }
    /* A BAR1 mapping of one of this client's objects that GEM_CLOSE never
     * gave back: the client free below takes the memory, and the mapping
     * would go on pointing at it. The unmap needs the GPU lock, which the
     * frees below must not hold, so it is taken for this alone. */
    if (hCtxClient != g_grAllocCache[gpuInstance].hClient &&
        _eclipse_gem_bar1_any(gpuInstance, hCtxClient) &&
        rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT) == NV_OK)
    {
        _eclipse_gem_bar1_release(pGpu, gpuInstance, hCtxClient, 0);
        rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    }
    /* Reverse dependency order, matching ctx_alloc's failure cleanup: freeing
     * the channel tears down its bound compute object and takes it off the
     * runlist; freeing the VA space drops every VM_BIND mapping still in it.
     * Freeing the client below would do all of this on its own, but doing it
     * in order keeps the teardown identical to the one the shared client got,
     * so a wedged channel still gets descheduled and unwound deliberately. */
    if (g_ctx3dObj[gpuInstance][ctxIdx] != 0)
    {
        pRmApi->Free(pRmApi, hCtxClient, g_ctx3dObj[gpuInstance][ctxIdx]);
        g_ctx3dObj[gpuInstance][ctxIdx] = 0;
    }
    if (pCtx->hCompute != 0)  pRmApi->Free(pRmApi, hCtxClient, pCtx->hCompute);
    if (pCtx->hChannel != 0)  pRmApi->Free(pRmApi, hCtxClient, pCtx->hChannel);
    if (pCtx->hNotifier != 0) pRmApi->Free(pRmApi, hCtxClient, pCtx->hNotifier);
    if (pCtx->hVirtBuf != 0)  pRmApi->Free(pRmApi, hCtxClient, pCtx->hVirtBuf);
    if (pCtx->hPhysBuf != 0)  pRmApi->Free(pRmApi, hCtxClient, pCtx->hPhysBuf);
    if (pCtx->hUserd != 0)    pRmApi->Free(pRmApi, hCtxClient, pCtx->hUserd);
    if (pCtx->hCtxShare != 0) pRmApi->Free(pRmApi, hCtxClient, pCtx->hCtxShare);
    if (pCtx->hTsg != 0)      pRmApi->Free(pRmApi, hCtxClient, pCtx->hTsg);
    if (pCtx->hVas != 0)      pRmApi->Free(pRmApi, hCtxClient, pCtx->hVas);

    /* And last the context's own client, which takes its device with it. This
     * is also what removes the process from nvidia-smi's table: the client is
     * the thing that carried its pid. Only ever OUR client -- ctx0 and a
     * context that never got one share the ladder's, which must survive. */
    if (g_ctxClient[gpuInstance][ctxIdx] != 0)
    {
        NV_STATUS freeStatus = pRmApi->Free(pRmApi, g_ctxClient[gpuInstance][ctxIdx], g_ctxClient[gpuInstance][ctxIdx]);
        nv_printf(0, "[eclipse-rm-trace] ctx%u: Free(hClient=0x%x) -> 0x%x\n",
                  ctxIdx, g_ctxClient[gpuInstance][ctxIdx], freeStatus);
        g_ctxClient[gpuInstance][ctxIdx] = 0;
        g_ctxDevice[gpuInstance][ctxIdx] = 0;
    }

    portMemSet(pCtx, 0, sizeof(*pCtx));
    g_ctxDone[gpuInstance][ctxIdx] = NV_FALSE;

    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return NV_OK;
}

/*
 * Tear down and uncache context 0's singleton step17 channel, so a later
 * step17 call rebuilds a fresh GPFIFO/USERD/VAS binding instead of reusing a
 * potentially wedged channel across compositor respawns.
 *
 * Preconditions:
 *  - step16 remains alive (shared ladder stays cached in g_grAllocCache[gpuInstance])
 *  - caller already released ctx0's fast USERD map (exec_fast_release ctx0),
 *    so no submit path still dereferences the old USERD window
 *
 * Idempotent: if step17 was never completed (or was already reset), this is a
 * no-op that returns NV_OK.
 */
NV_STATUS eclipse_rm_ctx0_reset(NvU32 gpuInstance)
{
    OBJGPU *pGpu;
    RM_API *pRmApi;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;

    if (!g_grChanDone[gpuInstance])
    {
        return NV_OK;
    }
    if (!eclipseLadderSlot(gpuInstance, "ctx0_reset"))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    /* API lock ONLY; see eclipse_rm_step17 for why not the GPU lock. Los
     * controles que van al GSP lo toman por su cuenta
     * (`_eclipse_rm_control_locked`). */
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pRmApi = rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL);

    /* Drop peer-fence mappings that involve ctx0 (as consumer or producer)
     * before freeing ctx0's hPhysBuf — otherwise other ctxs keep stale VAs.
     * As producer, ctx0's page is duped into each consumer's own client now,
     * so the drop has to go through the consumer's handles; the helper does
     * that from the index alone. */
    {
        NvU32 i;
        const NvU32 ctx0 = 0;
        for (i = 0; i < ECLIPSE_MAX_CTX; i++)
        {
            _eclipse_rm_peer_fence_drop(pRmApi, gpuInstance, i, ctx0);
            _eclipse_rm_peer_fence_drop(pRmApi, gpuInstance, ctx0, i);
        }
    }

    if (g_grChanCache[gpuInstance].hCompute != 0)
    {
        status = pRmApi->Free(pRmApi, g_grAllocCache[gpuInstance].hClient, g_grChanCache[gpuInstance].hCompute);
        if (status != NV_OK)
        {
            nv_printf(0, "[eclipse-rm-trace] ctx0_reset: Free(hCompute=0x%x) -> 0x%x\n",
                      g_grChanCache[gpuInstance].hCompute, status);
            rmapiLockRelease();
            gpumgrThreadDisableExpandedGpuVisibility();
            threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
            return status;
        }
    }
    if (g_grChanCache[gpuInstance].hChannel != 0)
    {
        NVA06F_CTRL_GPFIFO_SCHEDULE_PARAMS sched;
        NV_STATUS schedStatus;
        portMemSet(&sched, 0, sizeof(sched));
        sched.bEnable = NV_FALSE;
        schedStatus = _eclipse_rm_control_locked(pRmApi, pGpu,
                                      g_grAllocCache[gpuInstance].hClient, g_grChanCache[gpuInstance].hChannel,
                                      NVA06F_CTRL_CMD_GPFIFO_SCHEDULE, &sched, sizeof(sched));
        if (schedStatus != NV_OK)
        {
            nv_printf(0, "[eclipse-rm-trace] ctx0_reset: deschedule(hChannel=0x%x) -> 0x%x\n",
                      g_grChanCache[gpuInstance].hChannel, schedStatus);
        }
        status = pRmApi->Free(pRmApi, g_grAllocCache[gpuInstance].hClient, g_grChanCache[gpuInstance].hChannel);
        if (status != NV_OK)
        {
            nv_printf(0, "[eclipse-rm-trace] ctx0_reset: Free(hChannel=0x%x) -> 0x%x (cache kept)\n",
                      g_grChanCache[gpuInstance].hChannel, status);
            rmapiLockRelease();
            gpumgrThreadDisableExpandedGpuVisibility();
            threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
            return status;
        }
    }
    if (g_grChanCache[gpuInstance].hNotifier != 0)
        pRmApi->Free(pRmApi, g_grAllocCache[gpuInstance].hClient, g_grChanCache[gpuInstance].hNotifier);
    if (g_grChanCache[gpuInstance].hVirtBuf != 0)
        pRmApi->Free(pRmApi, g_grAllocCache[gpuInstance].hClient, g_grChanCache[gpuInstance].hVirtBuf);
    if (g_grChanCache[gpuInstance].hPhysBuf != 0)
        pRmApi->Free(pRmApi, g_grAllocCache[gpuInstance].hClient, g_grChanCache[gpuInstance].hPhysBuf);
    if (g_grChanCache[gpuInstance].hUserd != 0)
        pRmApi->Free(pRmApi, g_grAllocCache[gpuInstance].hClient, g_grChanCache[gpuInstance].hUserd);

    portMemSet(&g_grChanCache[gpuInstance], 0, sizeof(g_grChanCache[gpuInstance]));
    g_grChanDone[gpuInstance] = NV_FALSE;
    nv_printf(0, "[eclipse-rm-trace] ctx0_reset: step17 channel cache cleared; next step17 rebuilds ctx0\n");

    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return NV_OK;
}

/*
 * Step-18: the first Eclipse-authored GPU execution. Everything before this
 * point allocated and scheduled; nothing ever made the GPU *fetch and run*
 * methods we wrote. This step does, on the live step-17 channel:
 *
 *   CPU-map the 64 KiB channel buffer (sysmem) and the USERD (vidmem via
 *   BAR1, exactly channelFillGpFifo's memmgrMemDescBeginTransfer recipe) ->
 *   write a method stream at +0x0:
 *     - NVC46F host semaphore RELEASE (SEM_ADDR/PAYLOAD/EXECUTE) to
 *       GPU VA buf+0x8000: proves ESCHED/PBDMA fetched and executed our
 *       pushbuffer (no engine involved), payload 0x0EC11B5E
 *     - SET_OBJECT(subch 1) = TURING_COMPUTE_A, then NVC5C0
 *       SET_REPORT_SEMAPHORE_A..D RELEASE to GPU VA buf+0x8040: proves the
 *       GR/compute engine context-switched into OUR channel (golden context
 *       load) and processed class methods, payload 0x600DC0DE
 *   -> GP_ENTRY0/1 (NV906F format) at ring slot 0 (buf+0xC000) ->
 *   USERD->GPPut = 1 -> work-submit token (kfifoGenerateWorkSubmitToken,
 *   runlistId | chId per kernel_fifo_tu102.c) -> usermode doorbell
 *   (kfifoUpdateUsermodeDoorbell_HAL = NV_VIRTUAL_FUNCTION_DOORBELL write)
 *   -> CPU-poll both semaphores in the sysmem buffer.
 *
 * Every piece is the RM's own submit path (channel_utils.c channelFillGpFifo
 * / channelPushMethod encoding), transliterated for our raw RMAPI channel.
 * Both semaphore observations are reported with poll iteration counts, so a
 * hardware run distinguishes "PBDMA never fetched" (host sem timeout) from
 * "engine never switched in" (host OK, engine timeout). Idempotent via
 * cache; requires step17 in the same boot.
 */
typedef struct EclipseGrLaunch
{
    NvU32 lookupStatus;   /* KernelChannel + memdescs located */
    NvU32 mapStatus;      /* CPU mappings of channel buffer + USERD */
    NvU32 tokenStatus;    /* work-submit token generation */
    NvU32 submitStatus;   /* methods + GP entry + GPPut + doorbell */
    NvU32 hostSemStatus;  /* NV_OK = host semaphore landed, 0x65 = timeout */
    NvU32 engSemStatus;   /* NV_OK = compute report semaphore landed */
    NvU32 workToken;
    NvU32 runlistId;
    NvU32 hostSemValue;   /* CPU readback (expect 0x0EC11B5E) */
    NvU32 engSemValue;    /* CPU readback (expect 0x600DC0DE) */
    NvU32 hostPollIters;  /* 1 ms units until seen */
    NvU32 engPollIters;
    NvU32 pushDwords;     /* method stream length actually submitted */
} EclipseGrLaunch;

static EclipseGrLaunch g_grLaunchCache;
static NvBool g_grLaunchDone = NV_FALSE;

#define ECLIPSE_LAUNCH_HOST_SEM_OFF 0x8000
#define ECLIPSE_LAUNCH_ENG_SEM_OFF  0x8040
/* Graphics (3D class) report semaphore used by ctx_prime's second stage.
 * Kept off 0x8080 so it never collides with ECLIPSE_LAUNCH_QMD_SEM_OFF. */
#define ECLIPSE_LAUNCH_GR_SEM_OFF   0x80A0
#define ECLIPSE_LAUNCH_HOST_PAYLOAD 0x0EC11B5E
#define ECLIPSE_LAUNCH_ENG_PAYLOAD  0x600DC0DE
#define ECLIPSE_LAUNCH_GR_PAYLOAD   0x3DC0FFEE
#define ECLIPSE_LAUNCH_POLL_MS      3000

#define ECLIPSE_PUSH_HDR(subch, mthd, count)                       \
    (DRF_DEF(906F, _DMA, _SEC_OP, _INC_METHOD) |                   \
     DRF_NUM(906F, _DMA, _METHOD_ADDRESS, (mthd) >> 2) |           \
     DRF_NUM(906F, _DMA, _METHOD_SUBCHANNEL, (subch)) |            \
     DRF_NUM(906F, _DMA, _METHOD_COUNT, (count)))

/* Eclipse-side (os_interface.rs) calibrated microsecond delay. */
extern NV_STATUS os_delay_us(NvU32 microseconds);

NV_STATUS eclipse_rm_step18(NvU32 gpuInstance, EclipseGrLaunch *pOut)
{
    OBJGPU *pGpu;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    KernelChannel *pKernelChannel = NULL;
    KernelFifo *pKernelFifo;
    MemoryManager *pMemoryManager;
    Memory *pBufMemory = NULL;
    MEMORY_DESCRIPTOR *pBufMemDesc = NULL;
    MEMORY_DESCRIPTOR *pUserdMemDesc = NULL;
    NvU8 *pBufCpu = NULL;
    NvU8 *pUserdCpu = NULL;
    NvU32 userdFlags = TRANSFER_FLAGS_USE_BAR1 |
                       TRANSFER_FLAGS_SHADOW_ALLOC |
                       TRANSFER_FLAGS_SHADOW_INIT_MEM;

    if (pOut == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    if (eclipseDemoForeignGpu(gpuInstance, "step18"))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    if (g_grLaunchDone)
    {
        portMemCopy(pOut, sizeof(*pOut), &g_grLaunchCache, sizeof(g_grLaunchCache));
        return NV_OK;
    }
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->lookupStatus  = 0xFFFFFFFF;
    pOut->mapStatus     = 0xFFFFFFFF;
    pOut->tokenStatus   = 0xFFFFFFFF;
    pOut->submitStatus  = 0xFFFFFFFF;
    pOut->hostSemStatus = 0xFFFFFFFF;
    pOut->engSemStatus  = 0xFFFFFFFF;

    if (!g_grChanDone[gpuInstance])
    {
        return NV_ERR_INVALID_STATE; /* run step17 first */
    }

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    /*
     * Unlike step-16/17 (allocation, which asserts the GPU lock is NOT
     * held), step-18 does no allocation but DOES CPU-map the USERD out of
     * vidmem via the FB aperture (kbusMapFbAperture_HAL), which asserts
     * rmDeviceGpuLockIsOwner. So we additionally hold the GPU lock across
     * the whole map/submit/poll -- exactly like RM's own CeUtils submit
     * path. API lock first, then GPU locks (standard RM lock order).
     */
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pKernelFifo = GPU_GET_KERNEL_FIFO(pGpu);
    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);

    /* 1. Locate the live objects behind the step-17 handles. */
    {
        NvU32 subdevInst;
        status = serverGetClientUnderLock(&g_resServ, g_grAllocCache[gpuInstance].hClient, &pRsClient);
        if (status == NV_OK)
            status = CliGetKernelChannel(pRsClient, g_grChanCache[gpuInstance].hChannel, &pKernelChannel);
        if (status == NV_OK)
            status = memGetByHandle(pRsClient, g_grChanCache[gpuInstance].hPhysBuf, &pBufMemory);
        if (status == NV_OK)
        {
            pBufMemDesc = pBufMemory->pMemDesc;
            subdevInst = gpumgrGetSubDeviceInstanceFromGpu(pGpu);
            pUserdMemDesc = pKernelChannel->pUserdSubDeviceMemDesc[subdevInst];
            if (pBufMemDesc == NULL || pUserdMemDesc == NULL)
                status = NV_ERR_INVALID_STATE;
        }
        pOut->lookupStatus = status;
        nv_printf(0, "[eclipse-rm-trace] step18: lookup (chan/buf/userd) -> 0x%x\n",
                  pOut->lookupStatus);
        if (status != NV_OK) goto report;
    }

    /* 2. CPU mappings: sysmem buffer direct, USERD via BAR1 (channel_utils
     *    channelFillGpFifo's exact transfer flags). */
    {
        pBufCpu = memmgrMemDescBeginTransfer(pMemoryManager, pBufMemDesc,
                                             TRANSFER_FLAGS_NONE);
        pUserdCpu = memmgrMemDescBeginTransfer(pMemoryManager, pUserdMemDesc,
                                               userdFlags);
        pOut->mapStatus = (pBufCpu != NULL && pUserdCpu != NULL)
                              ? NV_OK : NV_ERR_GENERIC;
        nv_printf(0, "[eclipse-rm-trace] step18: CPU map buf=%s userd=%s -> 0x%x\n",
                  pBufCpu ? "ok" : "NULL", pUserdCpu ? "ok" : "NULL",
                  pOut->mapStatus);
        if (pOut->mapStatus != NV_OK) goto report;
    }

    /* 3. Work-submit token (kernel_fifo_tu102: runlistId | chId). */
    {
        pOut->tokenStatus = kfifoGenerateWorkSubmitToken(pGpu, pKernelFifo,
                                                         pKernelChannel,
                                                         &pOut->workToken,
                                                         NV_TRUE);
        pOut->runlistId = kchannelGetRunlistId(pKernelChannel);
        nv_printf(0, "[eclipse-rm-trace] step18: work token -> 0x%x token=0x%x runlist=%u\n",
                  pOut->tokenStatus, pOut->workToken, pOut->runlistId);
        if (pOut->tokenStatus != NV_OK) goto report;
    }

    /* 4. Method stream + GP entry + GPPut + doorbell. */
    {
        volatile NvU32 *pb = (volatile NvU32 *)pBufCpu;
        volatile NvU32 *gp = (volatile NvU32 *)(pBufCpu + ECLIPSE_CHAN_GPFIFO_OFF);
        volatile Nvc46fControl *pUserd = (volatile Nvc46fControl *)pUserdCpu;
        NvU64 semHostVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_LAUNCH_HOST_SEM_OFF;
        NvU64 semEngVA  = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_LAUNCH_ENG_SEM_OFF;
        NvU32 n = 0;
        NvU32 gpEntry0, gpEntry1;

        /* Clear the semaphore landing zones first. */
        pb[ECLIPSE_LAUNCH_HOST_SEM_OFF / 4] = 0;
        pb[ECLIPSE_LAUNCH_ENG_SEM_OFF / 4]  = 0;

        /* Host semaphore RELEASE: SEM_ADDR_LO..SEM_EXECUTE (0x5c..0x6c). */
        pb[n++] = ECLIPSE_PUSH_HDR(0, NVC46F_SEM_ADDR_LO, 5);
        pb[n++] = NvU64_LO32(semHostVA);
        pb[n++] = DRF_NUM(C46F, _SEM_ADDR_HI, _OFFSET, NvU64_HI32(semHostVA));
        pb[n++] = ECLIPSE_LAUNCH_HOST_PAYLOAD;
        pb[n++] = 0; /* PAYLOAD_HI */
        pb[n++] = DRF_DEF(C46F, _SEM_EXECUTE, _OPERATION, _RELEASE) |
                  DRF_DEF(C46F, _SEM_EXECUTE, _RELEASE_WFI, _DIS) |
                  DRF_DEF(C46F, _SEM_EXECUTE, _PAYLOAD_SIZE, _32BIT) |
                  DRF_DEF(C46F, _SEM_EXECUTE, _RELEASE_TIMESTAMP, _DIS);

        /* Bind TURING_COMPUTE_A on subchannel 1, then engine report
         * semaphore RELEASE through the compute FE. */
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC46F_SET_OBJECT, 1);
        pb[n++] = TURING_COMPUTE_A;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SET_REPORT_SEMAPHORE_A, 4);
        pb[n++] = DRF_NUM(C5C0, _SET_REPORT_SEMAPHORE_A, _OFFSET_UPPER,
                          NvU64_HI32(semEngVA));
        pb[n++] = NvU64_LO32(semEngVA);
        pb[n++] = ECLIPSE_LAUNCH_ENG_PAYLOAD;
        pb[n++] = DRF_DEF(C5C0, _SET_REPORT_SEMAPHORE_D, _OPERATION, _RELEASE) |
                  DRF_DEF(C5C0, _SET_REPORT_SEMAPHORE_D, _STRUCTURE_SIZE, _ONE_WORD);

        /* Stage 2: GRAPHICS golden context on ctx0 (same reason as
         * eclipse_rm_ctx_prime). Without this, any client that falls back to
         * ctx 0 and issues SET_OBJECT(TURING_A) cold-loads GR and can hang
         * FECS mid-RESTORE. Clear + poll the GR sem below with the eng one. */
        pb[ECLIPSE_LAUNCH_GR_SEM_OFF / 4] = 0;
        {
            NvU64 semGrVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_LAUNCH_GR_SEM_OFF;
            pb[n++] = ECLIPSE_PUSH_HDR(0, NVC46F_SET_OBJECT, 1);
            pb[n++] = TURING_A;
            pb[n++] = ECLIPSE_PUSH_HDR(0, NVC597_SET_REPORT_SEMAPHORE_A, 4);
            pb[n++] = DRF_NUM(C597, _SET_REPORT_SEMAPHORE_A, _OFFSET_UPPER,
                              NvU64_HI32(semGrVA));
            pb[n++] = NvU64_LO32(semGrVA);
            pb[n++] = ECLIPSE_LAUNCH_GR_PAYLOAD;
            pb[n++] = DRF_DEF(C597, _SET_REPORT_SEMAPHORE_D, _OPERATION, _RELEASE) |
                      DRF_DEF(C597, _SET_REPORT_SEMAPHORE_D, _STRUCTURE_SIZE, _ONE_WORD);
        }
        pOut->pushDwords = n;

        /* GP entry 0 (NV906F format, channelFillGpFifo verbatim). */
        gpEntry0 = DRF_DEF(906F, _GP_ENTRY0, _NO_CONTEXT_SWITCH, _FALSE) |
                   DRF_NUM(906F, _GP_ENTRY0, _GET, NvU64_LO32(g_grChanCache[gpuInstance].bufGpuVA) >> 2);
        gpEntry1 = DRF_NUM(906F, _GP_ENTRY1, _GET_HI, NvU64_HI32(g_grChanCache[gpuInstance].bufGpuVA)) |
                   DRF_NUM(906F, _GP_ENTRY1, _LENGTH, n) |
                   DRF_DEF(906F, _GP_ENTRY1, _LEVEL, _MAIN);
        gp[0] = gpEntry0;
        gp[1] = gpEntry1;
        osFlushCpuWriteCombineBuffer();

        pUserd->GPPut = 1;
        osFlushCpuWriteCombineBuffer();

        status = kbusFlushPcieForBar0Doorbell_HAL(pGpu, GPU_GET_KERNEL_BUS(pGpu));
        if (status == NV_OK)
        {
            status = kfifoUpdateUsermodeDoorbell_HAL(pGpu, pKernelFifo,
                                                     pOut->workToken);
        }
        pOut->submitStatus = status;
        nv_printf(0, "[eclipse-rm-trace] step18: submit (%u dwords, GPPut=1, doorbell) -> 0x%x\n",
                  n, pOut->submitStatus);
        if (status != NV_OK) goto report;
    }

    /* 5+6. CPU-poll host + compute + GRAPHICS semaphores (1 ms ticks). */
    {
        volatile NvU32 *pHostSem = (volatile NvU32 *)(pBufCpu + ECLIPSE_LAUNCH_HOST_SEM_OFF);
        volatile NvU32 *pEngSem  = (volatile NvU32 *)(pBufCpu + ECLIPSE_LAUNCH_ENG_SEM_OFF);
        volatile NvU32 *pGrSem   = (volatile NvU32 *)(pBufCpu + ECLIPSE_LAUNCH_GR_SEM_OFF);
        NvBool grLanded = NV_FALSE;
        NvU32 grVal = 0;
        NvU32 i;
        for (i = 0; i < ECLIPSE_LAUNCH_POLL_MS; i++)
        {
            if (pOut->hostSemStatus != NV_OK && *pHostSem == ECLIPSE_LAUNCH_HOST_PAYLOAD)
            {
                pOut->hostSemStatus = NV_OK;
                pOut->hostPollIters = i;
            }
            if (pOut->engSemStatus != NV_OK && *pEngSem == ECLIPSE_LAUNCH_ENG_PAYLOAD)
            {
                pOut->engSemStatus = NV_OK;
                pOut->engPollIters = i;
            }
            if (!grLanded && *pGrSem == ECLIPSE_LAUNCH_GR_PAYLOAD)
                grLanded = NV_TRUE;
            if (pOut->hostSemStatus == NV_OK && pOut->engSemStatus == NV_OK && grLanded)
                break;
            os_delay_us(1000);
        }
        pOut->hostSemValue = *pHostSem;
        pOut->engSemValue  = *pEngSem;
        grVal = *pGrSem;
        if (pOut->hostSemStatus != NV_OK)
        {
            pOut->hostSemStatus = NV_ERR_TIMEOUT;
            pOut->hostPollIters = i;
        }
        if (pOut->engSemStatus != NV_OK)
        {
            pOut->engSemStatus = NV_ERR_TIMEOUT;
            pOut->engPollIters = i;
        }
        /* Fold GRAPHICS into engSemStatus so the existing FFI / cache gate
         * refuses a half-primed ctx0 (compute OK, 3D cold). */
        if (!grLanded)
            pOut->engSemStatus = NV_ERR_TIMEOUT;
        nv_printf(0, "[eclipse-rm-trace] step18: host sem 0x%x (val=0x%x @%u ms) "
                  "eng sem 0x%x (val=0x%x @%u ms) gr sem %s (val=0x%x)\n",
                  pOut->hostSemStatus, pOut->hostSemValue, pOut->hostPollIters,
                  pOut->engSemStatus, pOut->engSemValue, pOut->engPollIters,
                  grLanded ? "OK -- GRAPHICS golden loaded" : "TIMEOUT",
                  grVal);
    }

report:
    if (pBufCpu != NULL)
        memmgrMemDescEndTransfer(pMemoryManager, pBufMemDesc, TRANSFER_FLAGS_NONE);
    if (pUserdCpu != NULL)
        memmgrMemDescEndTransfer(pMemoryManager, pUserdMemDesc, userdFlags);

    /* Cache only a fully-successful launch so a failed attempt can be
     * retried on the next read without a reboot. */
    if (pOut->hostSemStatus == NV_OK && pOut->engSemStatus == NV_OK)
    {
        portMemCopy(&g_grLaunchCache, sizeof(g_grLaunchCache), pOut, sizeof(*pOut));
        g_grLaunchDone = NV_TRUE;
    }

    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return NV_OK; /* per-stage statuses carry any failure */
}

/*
 * Step-19: the first real compute LAUNCH -- a minimal SASS kernel executing
 * on the TU106 SMs, driven by a QMD we build and submit through the live
 * step-17/18 channel. Everything before ran host/CE methods; this makes the
 * Streaming Multiprocessors fetch and run instructions we authored.
 *
 * QMD layout: Turing (TURING_COMPUTE_A / C5C0) consumes the VOLTA QMD
 * V02_02 (clc3c0 QMDV02_02), NOT the clc5c0 V02_03 header. Verified against
 * mesa's NAK compiler, which runs on real Turing: nak_fill_qmd dispatches
 * `cls_compute >= VOLTA_COMPUTE_A && < AMPERE_COMPUTE_A => Qmd2_2`
 * (clc3c0 QMDV02_02). The field bit positions below are from NVIDIA's
 * open-gpu-doc clc3c0qmd.h; the field VALUES and which-fields-to-set follow
 * NAK's Qmd2_2::new()/fill_qmd (version=(2,2), API_VISIBLE_CALL_LIMIT=
 * NO_CHECK, SAMPLER_INDEX=INDEPENDENTLY, SM_GLOBAL_CACHING_ENABLE=1, plus
 * dims/prog-addr/register-count/smem-config). The launch method sequence
 * (shared/local memory windows, SKED-cache invalidate, SEND_PCAS_A +
 * SEND_SIGNALING_PCAS_B) follows nvk's nvk_push_dispatch_state_init /
 * nvk_cmd_dispatch. QMD is 64 dwords (256 B), 256-B aligned for SEND_PCAS_A
 * (qmd>>8).
 *
 * Kernel: the minimal Turing (SM75) program -- a single EXIT (operandless,
 * invariant encoding) followed by NOP padding to a 128-B fetch block. It
 * uses no registers, shared, local, or barriers; it launches, every lane
 * hits EXIT, the CTA and 1x1x1 grid complete, and the QMD's RELEASE0
 * semaphore is written to sysmem where we CPU-poll it. That write is proof
 * the SMs ran OUR program. A store-from-kernel + params is step20.
 *
 * Diagnostics separate "QMD rejected by SKED" (submit path) from "grid
 * launched but SM never released" (kernel/exec), so a single boot pinpoints
 * whether anything is still off and, if so, whether it's the QMD or the
 * SASS. Idempotent once the RELEASE semaphore lands.
 */

/* Volta V02_02 QMD field positions (hi,lo), from open-gpu-doc clc3c0qmd.h. */
#define QMDF_SM_GLOBAL_CACHING_ENABLE   134,134
#define QMDF_SEMAPHORE_RELEASE_ENABLE0  138,138
#define QMDF_INVAL_TEX_HEADER_CACHE     186,186
#define QMDF_INVAL_TEX_SAMPLER_CACHE    187,187
#define QMDF_INVAL_TEX_DATA_CACHE       188,188
#define QMDF_INVAL_SHADER_DATA_CACHE    189,189
#define QMDF_INVAL_INSTRUCTION_CACHE    190,190
#define QMDF_INVAL_SHADER_CONST_CACHE   191,191
#define QMDF_RELEASE_MEMBAR_TYPE        366,366
#define QMDF_CWD_MEMBAR_TYPE            369,368
#define QMDF_API_VISIBLE_CALL_LIMIT     378,378
#define QMDF_SAMPLER_INDEX              382,382
#define QMDF_CTA_RASTER_WIDTH           415,384
#define QMDF_CTA_RASTER_HEIGHT          431,416
#define QMDF_CTA_RASTER_DEPTH           463,448
#define QMDF_MIN_SM_CONFIG_SHMEM        568,562
#define QMDF_MAX_SM_CONFIG_SHMEM        575,569
#define QMDF_QMD_VERSION                579,576
#define QMDF_QMD_MAJOR_VERSION          583,580
#define QMDF_CTA_THREAD_DIMENSION0      607,592
#define QMDF_CTA_THREAD_DIMENSION1      623,608
#define QMDF_CTA_THREAD_DIMENSION2      639,624
#define QMDF_REGISTER_COUNT_V           656,648
#define QMDF_TARGET_SM_CONFIG_SHMEM     663,657
#define QMDF_RELEASE0_ADDRESS_LOWER     767,736
#define QMDF_RELEASE0_ADDRESS_UPPER     775,768
#define QMDF_RELEASE0_STRUCTURE_SIZE    799,799
#define QMDF_RELEASE0_PAYLOAD           831,800
#define QMDF_PROGRAM_ADDRESS_LOWER      1567,1536
#define QMDF_PROGRAM_ADDRESS_UPPER      1584,1568

/* Set bits [hi:lo] of the packed QMD to val (handles any range/crossing). */
static void eclipse_qmd_set_field(NvU32 *qmd, NvU32 hi, NvU32 lo, NvU32 val)
{
    NvU32 b;
    for (b = lo; b <= hi; b++)
    {
        NvU32 bit = (val >> (b - lo)) & 1u;
        qmd[b >> 5] = (qmd[b >> 5] & ~(1u << (b & 31))) | (bit << (b & 31));
    }
}
#define QMD_SET(q, field, val) eclipse_qmd_set_field((q), field, (val))

/* Minimal Turing SM75 kernel: EXIT + NOP padding (128 B, one fetch block).
 * Encodings are verbatim sm_75 cuobjdump/nvdisasm pairs (low qword, then
 * high qword), dword order little-endian:
 *   EXIT ;  0x000000000000794d / 0x000fea0003800000
 *   NOP ;   0x0000000000007918 / 0x000fc00000000000
 * First hardware run confirmed the harness end-to-end and timed out only
 * on grid release -- the EXIT then lacked the 0x03800000 word (control-
 * flow instructions carry it; a malformed EXIT = illegal instruction =
 * trapped warp = grid never releases). */
static const NvU32 g_sm75ExitKernel[32] = {
    0x0000794d, 0x00000000, 0x03800000, 0x000fea00, /* EXIT */
    0x00007918, 0x00000000, 0x00000000, 0x000fc000, /* NOP  */
    0x00007918, 0x00000000, 0x00000000, 0x000fc000, /* NOP  */
    0x00007918, 0x00000000, 0x00000000, 0x000fc000, /* NOP  */
    0x00007918, 0x00000000, 0x00000000, 0x000fc000, /* NOP  */
    0x00007918, 0x00000000, 0x00000000, 0x000fc000, /* NOP  */
    0x00007918, 0x00000000, 0x00000000, 0x000fc000, /* NOP  */
    0x00007918, 0x00000000, 0x00000000, 0x000fc000, /* NOP  */
};

#define ECLIPSE_LAUNCH_KERNEL_OFF  0x1000   /* SASS program (>=0x80 aligned) */
#define ECLIPSE_LAUNCH_QMD_OFF     0x2000   /* QMD (256 B aligned for >>8)   */
#define ECLIPSE_LAUNCH_QMD_SEM_OFF 0x8080   /* QMD RELEASE0 landing zone     */
#define ECLIPSE_LAUNCH_QMD_PAYLOAD 0x5A55C0DE
#define ECLIPSE_LAUNCH_FENCE_OFF   0x80C0   /* post-PCAS host-fence zone     */
#define ECLIPSE_LAUNCH_FENCE_PAYLOAD 0xFE7C4ED0
#define ECLIPSE_LAUNCH_REG_COUNT   16       /* >= kernel usage (0); granular */

typedef struct EclipseGrCompute
{
    NvU32 lookupStatus;
    NvU32 mapStatus;
    NvU32 tokenStatus;
    NvU32 submitStatus;
    NvU32 fenceStatus;    /* NV_OK = host fence AFTER SEND_PCAS landed:
                           * proves the PBDMA consumed the compute stream */
    NvU32 semStatus;      /* NV_OK = QMD RELEASE0 landed, else timeout */
    NvU32 workToken;
    NvU32 runlistId;
    NvU32 fenceValue;
    NvU32 fenceIters;
    NvU32 semValue;       /* CPU readback (expect ECLIPSE_LAUNCH_QMD_PAYLOAD) */
    NvU32 pollIters;      /* 1 ms units until seen */
    NvU32 pushDwords;
    NvU32 reservedPad;    /* keep the NvU64s 8-byte aligned on both sides */
    NvU64 kernelVA;
    NvU64 qmdVA;
} EclipseGrCompute;

static EclipseGrCompute g_grComputeCache;
static NvBool g_grComputeDone = NV_FALSE;

#define ECLIPSE_LAUNCH_POLL_MS2 3000

NV_STATUS eclipse_rm_step19(NvU32 gpuInstance, EclipseGrCompute *pOut)
{
    OBJGPU *pGpu;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    KernelChannel *pKernelChannel = NULL;
    KernelFifo *pKernelFifo;
    MemoryManager *pMemoryManager;
    Memory *pBufMemory = NULL;
    MEMORY_DESCRIPTOR *pBufMemDesc = NULL;
    MEMORY_DESCRIPTOR *pUserdMemDesc = NULL;
    NvU8 *pBufCpu = NULL;
    NvU8 *pUserdCpu = NULL;
    NvU32 userdFlags = TRANSFER_FLAGS_USE_BAR1 |
                       TRANSFER_FLAGS_SHADOW_ALLOC |
                       TRANSFER_FLAGS_SHADOW_INIT_MEM;

    if (pOut == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    if (eclipseDemoForeignGpu(gpuInstance, "step19"))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    if (g_grComputeDone)
    {
        portMemCopy(pOut, sizeof(*pOut), &g_grComputeCache, sizeof(g_grComputeCache));
        return NV_OK;
    }
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->lookupStatus = 0xFFFFFFFF;
    pOut->mapStatus    = 0xFFFFFFFF;
    pOut->tokenStatus  = 0xFFFFFFFF;
    pOut->submitStatus = 0xFFFFFFFF;
    pOut->fenceStatus  = 0xFFFFFFFF;
    pOut->semStatus    = 0xFFFFFFFF;

    if (!g_grChanDone[gpuInstance])
    {
        return NV_ERR_INVALID_STATE; /* run step17 first */
    }

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    /* GPU lock: same as step18 -- we CPU-map the vidmem USERD via the FB
     * aperture, which asserts rmDeviceGpuLockIsOwner. */
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pKernelFifo = GPU_GET_KERNEL_FIFO(pGpu);
    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);

    /* 1. Locate the live channel + buffer + USERD (step-17 handles). */
    {
        NvU32 subdevInst;
        status = serverGetClientUnderLock(&g_resServ, g_grAllocCache[gpuInstance].hClient, &pRsClient);
        if (status == NV_OK)
            status = CliGetKernelChannel(pRsClient, g_grChanCache[gpuInstance].hChannel, &pKernelChannel);
        if (status == NV_OK)
            status = memGetByHandle(pRsClient, g_grChanCache[gpuInstance].hPhysBuf, &pBufMemory);
        if (status == NV_OK)
        {
            pBufMemDesc = pBufMemory->pMemDesc;
            subdevInst = gpumgrGetSubDeviceInstanceFromGpu(pGpu);
            pUserdMemDesc = pKernelChannel->pUserdSubDeviceMemDesc[subdevInst];
            if (pBufMemDesc == NULL || pUserdMemDesc == NULL)
                status = NV_ERR_INVALID_STATE;
        }
        pOut->lookupStatus = status;
        nv_printf(0, "[eclipse-rm-trace] step19: lookup -> 0x%x\n", pOut->lookupStatus);
        if (status != NV_OK) goto report;
    }

    /* 2. CPU-map channel buffer (sysmem) + USERD (BAR1). */
    {
        pBufCpu = memmgrMemDescBeginTransfer(pMemoryManager, pBufMemDesc, TRANSFER_FLAGS_NONE);
        pUserdCpu = memmgrMemDescBeginTransfer(pMemoryManager, pUserdMemDesc, userdFlags);
        pOut->mapStatus = (pBufCpu != NULL && pUserdCpu != NULL) ? NV_OK : NV_ERR_GENERIC;
        nv_printf(0, "[eclipse-rm-trace] step19: CPU map buf=%s userd=%s -> 0x%x\n",
                  pBufCpu ? "ok" : "NULL", pUserdCpu ? "ok" : "NULL", pOut->mapStatus);
        if (pOut->mapStatus != NV_OK) goto report;
    }

    pOut->kernelVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_LAUNCH_KERNEL_OFF;
    pOut->qmdVA    = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_LAUNCH_QMD_OFF;

    /* 3. Write the SASS kernel and build the QMD in the channel buffer. */
    {
        NvU32 *qmd = (NvU32 *)(pBufCpu + ECLIPSE_LAUNCH_QMD_OFF);
        NvU64 semVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_LAUNCH_QMD_SEM_OFF;
        portMemCopy(pBufCpu + ECLIPSE_LAUNCH_KERNEL_OFF, sizeof(g_sm75ExitKernel),
                    g_sm75ExitKernel, sizeof(g_sm75ExitKernel));
        portMemSet(qmd, 0, 256);
        /* Clear the RELEASE and post-PCAS fence landing zones. */
        *(volatile NvU32 *)(pBufCpu + ECLIPSE_LAUNCH_QMD_SEM_OFF) = 0;
        *(volatile NvU32 *)(pBufCpu + ECLIPSE_LAUNCH_FENCE_OFF) = 0;

        /* Constant init (NAK Qmd2_2::new). */
        QMD_SET(qmd, QMDF_QMD_MAJOR_VERSION, 2);
        QMD_SET(qmd, QMDF_QMD_VERSION, 2);
        QMD_SET(qmd, QMDF_API_VISIBLE_CALL_LIMIT, 1);   /* NO_CHECK */
        QMD_SET(qmd, QMDF_SAMPLER_INDEX, 0);            /* INDEPENDENTLY */
        QMD_SET(qmd, QMDF_SM_GLOBAL_CACHING_ENABLE, 1);
        /* Grid 1x1x1, block 32x1x1 (one warp). */
        QMD_SET(qmd, QMDF_CTA_RASTER_WIDTH, 1);
        QMD_SET(qmd, QMDF_CTA_RASTER_HEIGHT, 1);
        QMD_SET(qmd, QMDF_CTA_RASTER_DEPTH, 1);
        QMD_SET(qmd, QMDF_CTA_THREAD_DIMENSION0, 32);
        QMD_SET(qmd, QMDF_CTA_THREAD_DIMENSION1, 1);
        QMD_SET(qmd, QMDF_CTA_THREAD_DIMENSION2, 1);
        /* Program address (raw VA, no shift). */
        QMD_SET(qmd, QMDF_PROGRAM_ADDRESS_LOWER, (NvU32)(pOut->kernelVA & 0xFFFFFFFFu));
        QMD_SET(qmd, QMDF_PROGRAM_ADDRESS_UPPER, (NvU32)(pOut->kernelVA >> 32));
        QMD_SET(qmd, QMDF_REGISTER_COUNT_V, ECLIPSE_LAUNCH_REG_COUNT);
        /* Shared-mem config for TU106 (carveouts {32,64} KiB, 0 requested):
         * min=target=32KiB=hw9, max=64KiB=hw17 (NAK gv100_smem_size_to_hw). */
        QMD_SET(qmd, QMDF_MIN_SM_CONFIG_SHMEM, 9);
        QMD_SET(qmd, QMDF_TARGET_SM_CONFIG_SHMEM, 9);
        QMD_SET(qmd, QMDF_MAX_SM_CONFIG_SHMEM, 17);
        QMD_SET(qmd, QMDF_CWD_MEMBAR_TYPE, 1);          /* L1_SYSMEMBAR */
        QMD_SET(qmd, QMDF_RELEASE_MEMBAR_TYPE, 1);      /* FE_SYSMEMBAR */
        /* Completion semaphore: plain 1-word payload write on grid done. */
        QMD_SET(qmd, QMDF_SEMAPHORE_RELEASE_ENABLE0, 1);
        QMD_SET(qmd, QMDF_RELEASE0_ADDRESS_LOWER, (NvU32)(semVA & 0xFFFFFFFFu));
        QMD_SET(qmd, QMDF_RELEASE0_ADDRESS_UPPER, (NvU32)(semVA >> 32));
        QMD_SET(qmd, QMDF_RELEASE0_STRUCTURE_SIZE, 1);  /* ONE_WORD */
        QMD_SET(qmd, QMDF_RELEASE0_PAYLOAD, ECLIPSE_LAUNCH_QMD_PAYLOAD);
        osFlushCpuWriteCombineBuffer();
    }

    /* 4. Work-submit token (same channel as step18). */
    {
        pOut->tokenStatus = kfifoGenerateWorkSubmitToken(pGpu, pKernelFifo,
                                                         pKernelChannel,
                                                         &pOut->workToken, NV_TRUE);
        pOut->runlistId = kchannelGetRunlistId(pKernelChannel);
        nv_printf(0, "[eclipse-rm-trace] step19: token -> 0x%x token=0x%x runlist=%u\n",
                  pOut->tokenStatus, pOut->workToken, pOut->runlistId);
        if (pOut->tokenStatus != NV_OK) goto report;
    }

    /* 5. Compute launch method stream + GP entry + GPPut + doorbell. */
    {
        volatile NvU32 *pb = (volatile NvU32 *)pBufCpu; /* pushbuffer @ +0 */
        volatile NvU32 *gp = (volatile NvU32 *)(pBufCpu + ECLIPSE_CHAN_GPFIFO_OFF);
        volatile Nvc46fControl *pUserd = (volatile Nvc46fControl *)pUserdCpu;
        NvU32 n = 0, put, gpEntry0, gpEntry1;
        NvU64 pbVA = g_grChanCache[gpuInstance].bufGpuVA;

        /* Bind compute on subch 1, set shader windows, invalidate SKED,
         * then SEND_PCAS + SEND_SIGNALING_PCAS (nvk dispatch sequence). */
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SET_OBJECT, 1);
        pb[n++] = TURING_COMPUTE_A;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SET_SHADER_SHARED_MEMORY_WINDOW_A, 2);
        pb[n++] = 0;                 /* WINDOW_A: base>>32 = 0 */
        pb[n++] = 0xFE000000;        /* WINDOW_B: 0xfe << 24   */
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SET_SHADER_LOCAL_MEMORY_WINDOW_A, 2);
        pb[n++] = 0;
        pb[n++] = 0xFF000000;        /* 0xff << 24 */
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_INVALIDATE_SKED_CACHES, 1);
        pb[n++] = 0;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SEND_PCAS_A, 1);
        pb[n++] = (NvU32)(pOut->qmdVA >> 8);
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SEND_SIGNALING_PCAS_B, 1);
        pb[n++] = DRF_DEF(C5C0, _SEND_SIGNALING_PCAS_B, _INVALIDATE, _TRUE) |
                  DRF_DEF(C5C0, _SEND_SIGNALING_PCAS_B, _SCHEDULE, _TRUE);
        /* Host fence AFTER the PCAS methods: when this lands, the PBDMA
         * definitively consumed the whole compute stream (removes the
         * "did the methods even run?" ambiguity from grid-only timeouts). */
        {
            NvU64 fenceVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_LAUNCH_FENCE_OFF;
            pb[n++] = ECLIPSE_PUSH_HDR(0, NVC46F_SEM_ADDR_LO, 5);
            pb[n++] = NvU64_LO32(fenceVA);
            pb[n++] = DRF_NUM(C46F, _SEM_ADDR_HI, _OFFSET, NvU64_HI32(fenceVA));
            pb[n++] = ECLIPSE_LAUNCH_FENCE_PAYLOAD;
            pb[n++] = 0;
            pb[n++] = DRF_DEF(C46F, _SEM_EXECUTE, _OPERATION, _RELEASE) |
                      DRF_DEF(C46F, _SEM_EXECUTE, _RELEASE_WFI, _DIS) |
                      DRF_DEF(C46F, _SEM_EXECUTE, _PAYLOAD_SIZE, _32BIT);
        }
        pOut->pushDwords = n;

        put = pUserd->GPPut;         /* continue the ring after step18 */
        gpEntry0 = DRF_DEF(906F, _GP_ENTRY0, _NO_CONTEXT_SWITCH, _FALSE) |
                   DRF_NUM(906F, _GP_ENTRY0, _GET, NvU64_LO32(pbVA) >> 2);
        gpEntry1 = DRF_NUM(906F, _GP_ENTRY1, _GET_HI, NvU64_HI32(pbVA)) |
                   DRF_NUM(906F, _GP_ENTRY1, _LENGTH, n) |
                   DRF_DEF(906F, _GP_ENTRY1, _LEVEL, _MAIN);
        gp[(put % ECLIPSE_CHAN_GPFIFO_ENTRIES) * 2 + 0] = gpEntry0;
        gp[(put % ECLIPSE_CHAN_GPFIFO_ENTRIES) * 2 + 1] = gpEntry1;
        osFlushCpuWriteCombineBuffer();

        pUserd->GPPut = put + 1;
        osFlushCpuWriteCombineBuffer();

        status = kbusFlushPcieForBar0Doorbell_HAL(pGpu, GPU_GET_KERNEL_BUS(pGpu));
        if (status == NV_OK)
            status = kfifoUpdateUsermodeDoorbell_HAL(pGpu, pKernelFifo,
                                                     pOut->workToken);
        pOut->submitStatus = status;
        nv_printf(0, "[eclipse-rm-trace] step19: launch (%u dw, GPPut=%u, doorbell) -> 0x%x qmd=0x%llx prog=0x%llx\n",
                  n, put + 1, pOut->submitStatus, pOut->qmdVA, pOut->kernelVA);
        if (status != NV_OK) goto report;
    }

    /* 6. CPU-poll the post-PCAS fence AND the QMD RELEASE0 semaphore. */
    {
        volatile NvU32 *pSem = (volatile NvU32 *)(pBufCpu + ECLIPSE_LAUNCH_QMD_SEM_OFF);
        volatile NvU32 *pFence = (volatile NvU32 *)(pBufCpu + ECLIPSE_LAUNCH_FENCE_OFF);
        NvU32 i;
        for (i = 0; i < ECLIPSE_LAUNCH_POLL_MS2; i++)
        {
            if (pOut->fenceStatus != NV_OK && *pFence == ECLIPSE_LAUNCH_FENCE_PAYLOAD)
            {
                pOut->fenceStatus = NV_OK;
                pOut->fenceIters = i;
            }
            if (pOut->semStatus != NV_OK && *pSem == ECLIPSE_LAUNCH_QMD_PAYLOAD)
            {
                pOut->semStatus = NV_OK;
                pOut->pollIters = i;
            }
            if (pOut->fenceStatus == NV_OK && pOut->semStatus == NV_OK)
                break;
            os_delay_us(1000);
        }
        pOut->semValue = *pSem;
        pOut->fenceValue = *pFence;
        if (pOut->fenceStatus != NV_OK)
        {
            pOut->fenceStatus = NV_ERR_TIMEOUT;
            pOut->fenceIters = i;
        }
        if (pOut->semStatus != NV_OK)
        {
            pOut->semStatus = NV_ERR_TIMEOUT;
            pOut->pollIters = i;
        }
        nv_printf(0, "[eclipse-rm-trace] step19: pcas fence 0x%x (val=0x%x @%u ms) QMD release sem 0x%x (val=0x%x @%u ms)\n",
                  pOut->fenceStatus, pOut->fenceValue, pOut->fenceIters,
                  pOut->semStatus, pOut->semValue, pOut->pollIters);
    }

report:
    if (pBufCpu != NULL)
        memmgrMemDescEndTransfer(pMemoryManager, pBufMemDesc, TRANSFER_FLAGS_NONE);
    if (pUserdCpu != NULL)
        memmgrMemDescEndTransfer(pMemoryManager, pUserdMemDesc, userdFlags);

    if (pOut->semStatus == NV_OK)
    {
        portMemCopy(&g_grComputeCache, sizeof(g_grComputeCache), pOut, sizeof(*pOut));
        g_grComputeDone = NV_TRUE;
    }

    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return NV_OK; /* per-stage statuses carry any failure */
}

/*
 * Step-20: the first kernel that COMPUTES for Eclipse -- stores a value we
 * chose to an address we chose, from the SM. Same QMD/SEND_PCAS harness as
 * the hardware-proven step19, new program:
 *
 *   MOV R2, dest_lo ; MOV R3, dest_hi ; MOV R5, value ;
 *   STG.E.SYS [R2:R3], R5 ; EXIT ; (NOP pad)
 *
 * The destination VA and value are PATCHED into the instruction immediates
 * at runtime (no constant-buffer plumbing needed for this rung). Encodings
 * come from CuAssembler's sm_75 instruction repository -- a table solved
 * from real nvdisasm output -- and the extraction convention was validated
 * by reproducing our two hardware-proven pairs (EXIT 0x03800000/0x794d and
 * NOP 0x7918) plus two solver instances each for MOV-imm and STG.E.SYS:
 *   MOV Rd, imm32     low64 = imm<<32 | Rd<<16 | 0x7802, code-high 0xf00
 *   STG.E.SYS [Ra],Rd low64 = Rd<<32 | Ra<<24 | 0x7386, code-high 0x0010e900
 * Control words: quiet-NOP control with the stall field maxed (0x000fcf)
 * on every ALU/store instruction, so no scoreboard/latency assumptions;
 * EXIT/NOP keep their proven controls verbatim.
 *
 * Verification adds a third check beyond step19's fence + RELEASE0: after
 * the grid releases, CPU-read the destination dword and compare. RELEASE0
 * landing but the store missing would isolate a memory-path bug; both
 * landing = the SM executed a program that computed an effect we observe.
 */
#define ECLIPSE_STORE_KERNEL_OFF   0x1200   /* keep step19's kernel intact */
#define ECLIPSE_STORE_QMD_OFF      0x2100
#define ECLIPSE_STORE_DEST_OFF     0x8100
#define ECLIPSE_STORE_VALUE        0xEC0DE520
#define ECLIPSE_STORE_SEM_OFF      0x8180
#define ECLIPSE_STORE_SEM_PAYLOAD  0x5A55C0D2
#define ECLIPSE_STORE_FENCE_OFF    0x81C0
#define ECLIPSE_STORE_FENCE_PAYLOAD 0xFE7C4ED2

/* SM75 store kernel template; immediates at dword indices 1 (dest lo),
 * 5 (dest hi), 9 (value) are patched before submission. */
static const NvU32 g_sm75StoreKernel[32] = {
    0x00027802, 0xDEAD0000, 0x00000f00, 0x000fcf00, /* MOV R2, dest_lo   */
    0x00037802, 0x00000000, 0x00000f00, 0x000fcf00, /* MOV R3, dest_hi   */
    0x00057802, 0xEC0DE520, 0x00000f00, 0x000fcf00, /* MOV R5, value     */
    0x02007386, 0x00000005, 0x0010e900, 0x000fcf00, /* STG.E.SYS [R2],R5 */
    0x0000794d, 0x00000000, 0x03800000, 0x000fea00, /* EXIT              */
    0x00007918, 0x00000000, 0x00000000, 0x000fc000, /* NOP               */
    0x00007918, 0x00000000, 0x00000000, 0x000fc000, /* NOP               */
    0x00007918, 0x00000000, 0x00000000, 0x000fc000, /* NOP               */
};

typedef struct EclipseGrStore
{
    NvU32 lookupStatus;
    NvU32 mapStatus;
    NvU32 tokenStatus;
    NvU32 submitStatus;
    NvU32 fenceStatus;
    NvU32 semStatus;
    NvU32 storeStatus;   /* NV_OK = dest dword == ECLIPSE_STORE_VALUE */
    NvU32 workToken;
    NvU32 runlistId;
    NvU32 fenceValue;
    NvU32 fenceIters;
    NvU32 semValue;
    NvU32 semIters;
    NvU32 storeValue;    /* CPU readback of the kernel's destination */
    NvU32 pushDwords;
    NvU32 reservedPad;
    NvU64 kernelVA;
    NvU64 qmdVA;
    NvU64 destVA;
} EclipseGrStore;

static EclipseGrStore g_grStoreCache;
static NvBool g_grStoreDone = NV_FALSE;

NV_STATUS eclipse_rm_step20(NvU32 gpuInstance, EclipseGrStore *pOut)
{
    OBJGPU *pGpu;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    KernelChannel *pKernelChannel = NULL;
    KernelFifo *pKernelFifo;
    MemoryManager *pMemoryManager;
    Memory *pBufMemory = NULL;
    MEMORY_DESCRIPTOR *pBufMemDesc = NULL;
    MEMORY_DESCRIPTOR *pUserdMemDesc = NULL;
    NvU8 *pBufCpu = NULL;
    NvU8 *pUserdCpu = NULL;
    NvU32 userdFlags = TRANSFER_FLAGS_USE_BAR1 |
                       TRANSFER_FLAGS_SHADOW_ALLOC |
                       TRANSFER_FLAGS_SHADOW_INIT_MEM;

    if (pOut == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    if (eclipseDemoForeignGpu(gpuInstance, "step20"))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    if (g_grStoreDone)
    {
        portMemCopy(pOut, sizeof(*pOut), &g_grStoreCache, sizeof(g_grStoreCache));
        return NV_OK;
    }
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->lookupStatus = 0xFFFFFFFF;
    pOut->mapStatus    = 0xFFFFFFFF;
    pOut->tokenStatus  = 0xFFFFFFFF;
    pOut->submitStatus = 0xFFFFFFFF;
    pOut->fenceStatus  = 0xFFFFFFFF;
    pOut->semStatus    = 0xFFFFFFFF;
    pOut->storeStatus  = 0xFFFFFFFF;

    if (!g_grChanDone[gpuInstance])
    {
        return NV_ERR_INVALID_STATE; /* run step17 first */
    }

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pKernelFifo = GPU_GET_KERNEL_FIFO(pGpu);
    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);

    /* 1. Locate channel/buffer/USERD. */
    {
        NvU32 subdevInst;
        status = serverGetClientUnderLock(&g_resServ, g_grAllocCache[gpuInstance].hClient, &pRsClient);
        if (status == NV_OK)
            status = CliGetKernelChannel(pRsClient, g_grChanCache[gpuInstance].hChannel, &pKernelChannel);
        if (status == NV_OK)
            status = memGetByHandle(pRsClient, g_grChanCache[gpuInstance].hPhysBuf, &pBufMemory);
        if (status == NV_OK)
        {
            pBufMemDesc = pBufMemory->pMemDesc;
            subdevInst = gpumgrGetSubDeviceInstanceFromGpu(pGpu);
            pUserdMemDesc = pKernelChannel->pUserdSubDeviceMemDesc[subdevInst];
            if (pBufMemDesc == NULL || pUserdMemDesc == NULL)
                status = NV_ERR_INVALID_STATE;
        }
        pOut->lookupStatus = status;
        nv_printf(0, "[eclipse-rm-trace] step20: lookup -> 0x%x\n", pOut->lookupStatus);
        if (status != NV_OK) goto report;
    }

    /* 2. CPU maps. */
    {
        pBufCpu = memmgrMemDescBeginTransfer(pMemoryManager, pBufMemDesc, TRANSFER_FLAGS_NONE);
        pUserdCpu = memmgrMemDescBeginTransfer(pMemoryManager, pUserdMemDesc, userdFlags);
        pOut->mapStatus = (pBufCpu != NULL && pUserdCpu != NULL) ? NV_OK : NV_ERR_GENERIC;
        nv_printf(0, "[eclipse-rm-trace] step20: CPU map -> 0x%x\n", pOut->mapStatus);
        if (pOut->mapStatus != NV_OK) goto report;
    }

    pOut->kernelVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_STORE_KERNEL_OFF;
    pOut->qmdVA    = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_STORE_QMD_OFF;
    pOut->destVA   = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_STORE_DEST_OFF;

    /* 3. Patch + write the kernel, build the QMD. */
    {
        NvU32 kern[32];
        NvU32 *qmd = (NvU32 *)(pBufCpu + ECLIPSE_STORE_QMD_OFF);
        NvU64 semVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_STORE_SEM_OFF;
        portMemCopy(kern, sizeof(kern), g_sm75StoreKernel, sizeof(g_sm75StoreKernel));
        kern[1] = NvU64_LO32(pOut->destVA);   /* MOV R2, dest_lo */
        kern[5] = NvU64_HI32(pOut->destVA);   /* MOV R3, dest_hi */
        kern[9] = ECLIPSE_STORE_VALUE;        /* MOV R5, value   */
        portMemCopy(pBufCpu + ECLIPSE_STORE_KERNEL_OFF, sizeof(kern), kern, sizeof(kern));
        /* Clear landing zones: dest, sem, fence. */
        *(volatile NvU32 *)(pBufCpu + ECLIPSE_STORE_DEST_OFF) = 0;
        *(volatile NvU32 *)(pBufCpu + ECLIPSE_STORE_SEM_OFF) = 0;
        *(volatile NvU32 *)(pBufCpu + ECLIPSE_STORE_FENCE_OFF) = 0;

        portMemSet(qmd, 0, 256);
        QMD_SET(qmd, QMDF_QMD_MAJOR_VERSION, 2);
        QMD_SET(qmd, QMDF_QMD_VERSION, 2);
        QMD_SET(qmd, QMDF_API_VISIBLE_CALL_LIMIT, 1);
        QMD_SET(qmd, QMDF_SAMPLER_INDEX, 0);
        QMD_SET(qmd, QMDF_SM_GLOBAL_CACHING_ENABLE, 1);
        QMD_SET(qmd, QMDF_CTA_RASTER_WIDTH, 1);
        QMD_SET(qmd, QMDF_CTA_RASTER_HEIGHT, 1);
        QMD_SET(qmd, QMDF_CTA_RASTER_DEPTH, 1);
        QMD_SET(qmd, QMDF_CTA_THREAD_DIMENSION0, 32);
        QMD_SET(qmd, QMDF_CTA_THREAD_DIMENSION1, 1);
        QMD_SET(qmd, QMDF_CTA_THREAD_DIMENSION2, 1);
        QMD_SET(qmd, QMDF_PROGRAM_ADDRESS_LOWER, (NvU32)(pOut->kernelVA & 0xFFFFFFFFu));
        QMD_SET(qmd, QMDF_PROGRAM_ADDRESS_UPPER, (NvU32)(pOut->kernelVA >> 32));
        QMD_SET(qmd, QMDF_REGISTER_COUNT_V, ECLIPSE_LAUNCH_REG_COUNT);
        QMD_SET(qmd, QMDF_MIN_SM_CONFIG_SHMEM, 9);
        QMD_SET(qmd, QMDF_TARGET_SM_CONFIG_SHMEM, 9);
        QMD_SET(qmd, QMDF_MAX_SM_CONFIG_SHMEM, 17);
        QMD_SET(qmd, QMDF_CWD_MEMBAR_TYPE, 1);
        QMD_SET(qmd, QMDF_RELEASE_MEMBAR_TYPE, 1);
        QMD_SET(qmd, QMDF_SEMAPHORE_RELEASE_ENABLE0, 1);
        QMD_SET(qmd, QMDF_RELEASE0_ADDRESS_LOWER, (NvU32)(semVA & 0xFFFFFFFFu));
        QMD_SET(qmd, QMDF_RELEASE0_ADDRESS_UPPER, (NvU32)(semVA >> 32));
        QMD_SET(qmd, QMDF_RELEASE0_STRUCTURE_SIZE, 1);
        QMD_SET(qmd, QMDF_RELEASE0_PAYLOAD, ECLIPSE_STORE_SEM_PAYLOAD);
        osFlushCpuWriteCombineBuffer();
    }

    /* 4. Token. */
    {
        pOut->tokenStatus = kfifoGenerateWorkSubmitToken(pGpu, pKernelFifo,
                                                         pKernelChannel,
                                                         &pOut->workToken, NV_TRUE);
        pOut->runlistId = kchannelGetRunlistId(pKernelChannel);
        if (pOut->tokenStatus != NV_OK) goto report;
    }

    /* 5. Launch stream (step19 shape, step20 QMD) + fence. */
    {
        volatile NvU32 *pb = (volatile NvU32 *)pBufCpu;
        volatile NvU32 *gp = (volatile NvU32 *)(pBufCpu + ECLIPSE_CHAN_GPFIFO_OFF);
        volatile Nvc46fControl *pUserd = (volatile Nvc46fControl *)pUserdCpu;
        NvU32 n = 0, put, gpEntry0, gpEntry1;
        NvU64 pbVA = g_grChanCache[gpuInstance].bufGpuVA;
        NvU64 fenceVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_STORE_FENCE_OFF;

        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SET_OBJECT, 1);
        pb[n++] = TURING_COMPUTE_A;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SET_SHADER_SHARED_MEMORY_WINDOW_A, 2);
        pb[n++] = 0;
        pb[n++] = 0xFE000000;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SET_SHADER_LOCAL_MEMORY_WINDOW_A, 2);
        pb[n++] = 0;
        pb[n++] = 0xFF000000;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_INVALIDATE_SKED_CACHES, 1);
        pb[n++] = 0;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SEND_PCAS_A, 1);
        pb[n++] = (NvU32)(pOut->qmdVA >> 8);
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SEND_SIGNALING_PCAS_B, 1);
        pb[n++] = DRF_DEF(C5C0, _SEND_SIGNALING_PCAS_B, _INVALIDATE, _TRUE) |
                  DRF_DEF(C5C0, _SEND_SIGNALING_PCAS_B, _SCHEDULE, _TRUE);
        pb[n++] = ECLIPSE_PUSH_HDR(0, NVC46F_SEM_ADDR_LO, 5);
        pb[n++] = NvU64_LO32(fenceVA);
        pb[n++] = DRF_NUM(C46F, _SEM_ADDR_HI, _OFFSET, NvU64_HI32(fenceVA));
        pb[n++] = ECLIPSE_STORE_FENCE_PAYLOAD;
        pb[n++] = 0;
        pb[n++] = DRF_DEF(C46F, _SEM_EXECUTE, _OPERATION, _RELEASE) |
                  DRF_DEF(C46F, _SEM_EXECUTE, _RELEASE_WFI, _DIS) |
                  DRF_DEF(C46F, _SEM_EXECUTE, _PAYLOAD_SIZE, _32BIT);
        pOut->pushDwords = n;

        put = pUserd->GPPut;
        gpEntry0 = DRF_DEF(906F, _GP_ENTRY0, _NO_CONTEXT_SWITCH, _FALSE) |
                   DRF_NUM(906F, _GP_ENTRY0, _GET, NvU64_LO32(pbVA) >> 2);
        gpEntry1 = DRF_NUM(906F, _GP_ENTRY1, _GET_HI, NvU64_HI32(pbVA)) |
                   DRF_NUM(906F, _GP_ENTRY1, _LENGTH, n) |
                   DRF_DEF(906F, _GP_ENTRY1, _LEVEL, _MAIN);
        gp[(put % ECLIPSE_CHAN_GPFIFO_ENTRIES) * 2 + 0] = gpEntry0;
        gp[(put % ECLIPSE_CHAN_GPFIFO_ENTRIES) * 2 + 1] = gpEntry1;
        osFlushCpuWriteCombineBuffer();

        pUserd->GPPut = put + 1;
        osFlushCpuWriteCombineBuffer();

        status = kbusFlushPcieForBar0Doorbell_HAL(pGpu, GPU_GET_KERNEL_BUS(pGpu));
        if (status == NV_OK)
            status = kfifoUpdateUsermodeDoorbell_HAL(pGpu, pKernelFifo,
                                                     pOut->workToken);
        pOut->submitStatus = status;
        nv_printf(0, "[eclipse-rm-trace] step20: launch (%u dw, GPPut=%u) -> 0x%x qmd=0x%llx prog=0x%llx dest=0x%llx\n",
                  n, put + 1, pOut->submitStatus, pOut->qmdVA, pOut->kernelVA, pOut->destVA);
        if (status != NV_OK) goto report;
    }

    /* 6. Poll fence + RELEASE0, then read back the kernel's store. */
    {
        volatile NvU32 *pSem = (volatile NvU32 *)(pBufCpu + ECLIPSE_STORE_SEM_OFF);
        volatile NvU32 *pFence = (volatile NvU32 *)(pBufCpu + ECLIPSE_STORE_FENCE_OFF);
        volatile NvU32 *pDest = (volatile NvU32 *)(pBufCpu + ECLIPSE_STORE_DEST_OFF);
        NvU32 i;
        for (i = 0; i < ECLIPSE_LAUNCH_POLL_MS2; i++)
        {
            if (pOut->fenceStatus != NV_OK && *pFence == ECLIPSE_STORE_FENCE_PAYLOAD)
            {
                pOut->fenceStatus = NV_OK;
                pOut->fenceIters = i;
            }
            if (pOut->semStatus != NV_OK && *pSem == ECLIPSE_STORE_SEM_PAYLOAD)
            {
                pOut->semStatus = NV_OK;
                pOut->semIters = i;
            }
            if (pOut->fenceStatus == NV_OK && pOut->semStatus == NV_OK)
                break;
            os_delay_us(1000);
        }
        pOut->semValue = *pSem;
        pOut->fenceValue = *pFence;
        pOut->storeValue = *pDest;
        if (pOut->fenceStatus != NV_OK) { pOut->fenceStatus = NV_ERR_TIMEOUT; pOut->fenceIters = i; }
        if (pOut->semStatus != NV_OK)   { pOut->semStatus = NV_ERR_TIMEOUT;   pOut->semIters = i; }
        pOut->storeStatus = (pOut->storeValue == ECLIPSE_STORE_VALUE)
                                ? NV_OK : NV_ERR_INVALID_DATA;
        nv_printf(0, "[eclipse-rm-trace] step20: fence 0x%x (@%u ms) sem 0x%x (@%u ms) store 0x%x (val=0x%x)\n",
                  pOut->fenceStatus, pOut->fenceIters, pOut->semStatus, pOut->semIters,
                  pOut->storeStatus, pOut->storeValue);
    }

report:
    if (pBufCpu != NULL)
        memmgrMemDescEndTransfer(pMemoryManager, pBufMemDesc, TRANSFER_FLAGS_NONE);
    if (pUserdCpu != NULL)
        memmgrMemDescEndTransfer(pMemoryManager, pUserdMemDesc, userdFlags);

    if (pOut->semStatus == NV_OK && pOut->storeStatus == NV_OK)
    {
        portMemCopy(&g_grStoreCache, sizeof(g_grStoreCache), pOut, sizeof(*pOut));
        g_grStoreDone = NV_TRUE;
    }

    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return NV_OK; /* per-stage statuses carry any failure */
}

/*
 * Step-21: MULTI-THREAD computation -- 32 threads each compute their own
 * result and store it to their own slot: out[tid] = tid*3 + 7. This proves
 * per-thread execution (S2R thread-ID), integer math (IMAD), per-thread
 * address computation (IMAD.WIDE), per-thread stores, and -- critically --
 * real Volta+ scoreboarding: S2R is variable-latency, so it sets write-
 * barrier 0 and both consumers carry wait-mask bit 0 in their control
 * words. Control layout (delay[105:109), yield 109, wr_bar[110:113),
 * rd_bar[113:116), wt_mask[116:122)) is from mesa NAK's sm70_encode.rs and
 * was validated by exactly reproducing our two hardware-proven control
 * words (NOP delay=0/none, EXIT delay=5+yield).
 *
 * Instruction encodings are backed by CuAssembler's sm_75 corpus (3672
 * real nvdisasm records): S2R (SR_TID.X = idx 33) verbatim, IMAD form-4
 * (reg*imm+reg, signed bit 73) and IMAD.WIDE.U32 derived from corpus
 * instances and self-checked against them bit-exactly, STG.E.SYS already
 * proven on silicon in step20. No LDG on this rung: the corpus only
 * carries UR-addressed loads (useless for per-thread addresses), so loads
 * enter on the next rung via the corpus-verbatim ULDC+LDG[URn] pair.
 *
 * Verification: CPU zeroes out[32], the GPU fills it, the CPU checks all
 * 32 slots against 3*i+7 -- 32 distinct values only a correct per-thread
 * execution can produce. Reports match count + first mismatch.
 */
#define ECLIPSE_THREADS_KERNEL_OFF 0x1400
#define ECLIPSE_THREADS_QMD_OFF    0x2200
#define ECLIPSE_THREADS_OUT_OFF    0x8200   /* out[32] dwords = 128 B */
#define ECLIPSE_THREADS_SEM_OFF    0x8280
#define ECLIPSE_THREADS_SEM_PAYLOAD 0x5A55C0D3
#define ECLIPSE_THREADS_FENCE_OFF  0x82C0
#define ECLIPSE_THREADS_FENCE_PAYLOAD 0xFE7C4ED3

/* SM75, 12 instructions; patch dwords 5 (out_lo) and 9 (out_hi).
 *   S2R R0, SR_TID.X            (wr_bar 0)
 *   MOV R2, out_lo ; MOV R3, out_hi ; MOV R9, 7
 *   IMAD R8, R0, 3, R9          (wait b0)   R8 = tid*3 + 7
 *   IMAD.WIDE.U32 R2, R0, 4, R2 (wait b0)   R2:R3 = out + tid*4
 *   STG.E.SYS [R2], R8 ; EXIT ; NOP x4                          */
static const NvU32 g_sm75ThreadsKernel[48] = {
    0x00007919, 0x00000000, 0x00002100, 0x000e0200,
    0x00027802, 0xDEAD0000, 0x00000f00, 0x000fc400,
    0x00037802, 0x00000000, 0x00000f00, 0x000fc400,
    0x00097802, 0x00000007, 0x00000f00, 0x000fc400,
    0x00087824, 0x00000003, 0x078e0209, 0x001fca00,
    0x00027825, 0x00000004, 0x078e0002, 0x001fca00,
    0x02007386, 0x00000008, 0x0010e900, 0x000fc400,
    0x0000794d, 0x00000000, 0x03800000, 0x000fea00,
    0x00007918, 0x00000000, 0x00000000, 0x000fc000,
    0x00007918, 0x00000000, 0x00000000, 0x000fc000,
    0x00007918, 0x00000000, 0x00000000, 0x000fc000,
    0x00007918, 0x00000000, 0x00000000, 0x000fc000,
};

typedef struct EclipseGrThreads
{
    NvU32 lookupStatus;
    NvU32 mapStatus;
    NvU32 tokenStatus;
    NvU32 submitStatus;
    NvU32 fenceStatus;
    NvU32 semStatus;
    NvU32 verifyStatus;  /* NV_OK = all 32 out[i] == 3*i+7 */
    NvU32 workToken;
    NvU32 runlistId;
    NvU32 fenceIters;
    NvU32 semIters;
    NvU32 matchCount;    /* how many of the 32 slots verified */
    NvU32 firstBadIdx;   /* 0xFFFFFFFF = none */
    NvU32 firstBadVal;
    NvU32 pushDwords;
    NvU32 reservedPad;
    NvU64 kernelVA;
    NvU64 qmdVA;
    NvU64 outVA;
    /* MMU-fault telemetry (step23): filled from NV906F_CTRL_CMD_GET_MMU_
     * FAULT_INFO after a failed poll, so the fault address/type reach the
     * /proc formatter even when the nv_printf capture drops lines.
     * faultCtrlStatus = 0xFFFFFFFF means "not queried". */
    NvU32 faultCtrlStatus;
    NvU32 faultAddrHi;
    NvU32 faultAddrLo;
    NvU32 faultType;
} EclipseGrThreads;

static EclipseGrThreads g_grThreadsCache;
static NvBool g_grThreadsDone = NV_FALSE;

NV_STATUS eclipse_rm_step21(NvU32 gpuInstance, EclipseGrThreads *pOut)
{
    OBJGPU *pGpu;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    KernelChannel *pKernelChannel = NULL;
    KernelFifo *pKernelFifo;
    MemoryManager *pMemoryManager;
    Memory *pBufMemory = NULL;
    MEMORY_DESCRIPTOR *pBufMemDesc = NULL;
    MEMORY_DESCRIPTOR *pUserdMemDesc = NULL;
    NvU8 *pBufCpu = NULL;
    NvU8 *pUserdCpu = NULL;
    NvU32 userdFlags = TRANSFER_FLAGS_USE_BAR1 |
                       TRANSFER_FLAGS_SHADOW_ALLOC |
                       TRANSFER_FLAGS_SHADOW_INIT_MEM;

    if (pOut == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    if (eclipseDemoForeignGpu(gpuInstance, "step21"))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    if (g_grThreadsDone)
    {
        portMemCopy(pOut, sizeof(*pOut), &g_grThreadsCache, sizeof(g_grThreadsCache));
        return NV_OK;
    }
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->lookupStatus = 0xFFFFFFFF;
    pOut->mapStatus    = 0xFFFFFFFF;
    pOut->tokenStatus  = 0xFFFFFFFF;
    pOut->submitStatus = 0xFFFFFFFF;
    pOut->fenceStatus  = 0xFFFFFFFF;
    pOut->semStatus    = 0xFFFFFFFF;
    pOut->verifyStatus = 0xFFFFFFFF;
    pOut->firstBadIdx  = 0xFFFFFFFF;

    if (!g_grChanDone[gpuInstance])
    {
        return NV_ERR_INVALID_STATE; /* run step17 first */
    }

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pKernelFifo = GPU_GET_KERNEL_FIFO(pGpu);
    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);

    /* 1. Locate channel/buffer/USERD. */
    {
        NvU32 subdevInst;
        status = serverGetClientUnderLock(&g_resServ, g_grAllocCache[gpuInstance].hClient, &pRsClient);
        if (status == NV_OK)
            status = CliGetKernelChannel(pRsClient, g_grChanCache[gpuInstance].hChannel, &pKernelChannel);
        if (status == NV_OK)
            status = memGetByHandle(pRsClient, g_grChanCache[gpuInstance].hPhysBuf, &pBufMemory);
        if (status == NV_OK)
        {
            pBufMemDesc = pBufMemory->pMemDesc;
            subdevInst = gpumgrGetSubDeviceInstanceFromGpu(pGpu);
            pUserdMemDesc = pKernelChannel->pUserdSubDeviceMemDesc[subdevInst];
            if (pBufMemDesc == NULL || pUserdMemDesc == NULL)
                status = NV_ERR_INVALID_STATE;
        }
        pOut->lookupStatus = status;
        if (status != NV_OK) goto report;
    }

    /* 2. CPU maps. */
    {
        pBufCpu = memmgrMemDescBeginTransfer(pMemoryManager, pBufMemDesc, TRANSFER_FLAGS_NONE);
        pUserdCpu = memmgrMemDescBeginTransfer(pMemoryManager, pUserdMemDesc, userdFlags);
        pOut->mapStatus = (pBufCpu != NULL && pUserdCpu != NULL) ? NV_OK : NV_ERR_GENERIC;
        if (pOut->mapStatus != NV_OK) goto report;
    }

    pOut->kernelVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_THREADS_KERNEL_OFF;
    pOut->qmdVA    = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_THREADS_QMD_OFF;
    pOut->outVA    = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_THREADS_OUT_OFF;

    /* 3. Patch + write the kernel; zero out[]; build the QMD. */
    {
        NvU32 kern[48];
        NvU32 *qmd = (NvU32 *)(pBufCpu + ECLIPSE_THREADS_QMD_OFF);
        NvU64 semVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_THREADS_SEM_OFF;
        NvU32 i;
        portMemCopy(kern, sizeof(kern), g_sm75ThreadsKernel, sizeof(g_sm75ThreadsKernel));
        kern[5] = NvU64_LO32(pOut->outVA);   /* MOV R2, out_lo */
        kern[9] = NvU64_HI32(pOut->outVA);   /* MOV R3, out_hi */
        portMemCopy(pBufCpu + ECLIPSE_THREADS_KERNEL_OFF, sizeof(kern), kern, sizeof(kern));
        for (i = 0; i < 32; i++)
            ((volatile NvU32 *)(pBufCpu + ECLIPSE_THREADS_OUT_OFF))[i] = 0;
        *(volatile NvU32 *)(pBufCpu + ECLIPSE_THREADS_SEM_OFF) = 0;
        *(volatile NvU32 *)(pBufCpu + ECLIPSE_THREADS_FENCE_OFF) = 0;

        portMemSet(qmd, 0, 256);
        QMD_SET(qmd, QMDF_QMD_MAJOR_VERSION, 2);
        QMD_SET(qmd, QMDF_QMD_VERSION, 2);
        QMD_SET(qmd, QMDF_API_VISIBLE_CALL_LIMIT, 1);
        QMD_SET(qmd, QMDF_SAMPLER_INDEX, 0);
        QMD_SET(qmd, QMDF_SM_GLOBAL_CACHING_ENABLE, 1);
        QMD_SET(qmd, QMDF_CTA_RASTER_WIDTH, 1);
        QMD_SET(qmd, QMDF_CTA_RASTER_HEIGHT, 1);
        QMD_SET(qmd, QMDF_CTA_RASTER_DEPTH, 1);
        QMD_SET(qmd, QMDF_CTA_THREAD_DIMENSION0, 32);
        QMD_SET(qmd, QMDF_CTA_THREAD_DIMENSION1, 1);
        QMD_SET(qmd, QMDF_CTA_THREAD_DIMENSION2, 1);
        QMD_SET(qmd, QMDF_PROGRAM_ADDRESS_LOWER, (NvU32)(pOut->kernelVA & 0xFFFFFFFFu));
        QMD_SET(qmd, QMDF_PROGRAM_ADDRESS_UPPER, (NvU32)(pOut->kernelVA >> 32));
        QMD_SET(qmd, QMDF_REGISTER_COUNT_V, ECLIPSE_LAUNCH_REG_COUNT);
        QMD_SET(qmd, QMDF_MIN_SM_CONFIG_SHMEM, 9);
        QMD_SET(qmd, QMDF_TARGET_SM_CONFIG_SHMEM, 9);
        QMD_SET(qmd, QMDF_MAX_SM_CONFIG_SHMEM, 17);
        QMD_SET(qmd, QMDF_CWD_MEMBAR_TYPE, 1);
        QMD_SET(qmd, QMDF_RELEASE_MEMBAR_TYPE, 1);
        QMD_SET(qmd, QMDF_SEMAPHORE_RELEASE_ENABLE0, 1);
        QMD_SET(qmd, QMDF_RELEASE0_ADDRESS_LOWER, (NvU32)(semVA & 0xFFFFFFFFu));
        QMD_SET(qmd, QMDF_RELEASE0_ADDRESS_UPPER, (NvU32)(semVA >> 32));
        QMD_SET(qmd, QMDF_RELEASE0_STRUCTURE_SIZE, 1);
        QMD_SET(qmd, QMDF_RELEASE0_PAYLOAD, ECLIPSE_THREADS_SEM_PAYLOAD);
        osFlushCpuWriteCombineBuffer();
    }

    /* 4. Token. */
    {
        pOut->tokenStatus = kfifoGenerateWorkSubmitToken(pGpu, pKernelFifo,
                                                         pKernelChannel,
                                                         &pOut->workToken, NV_TRUE);
        pOut->runlistId = kchannelGetRunlistId(pKernelChannel);
        if (pOut->tokenStatus != NV_OK) goto report;
    }

    /* 5. Launch. */
    {
        volatile NvU32 *pb = (volatile NvU32 *)pBufCpu;
        volatile NvU32 *gp = (volatile NvU32 *)(pBufCpu + ECLIPSE_CHAN_GPFIFO_OFF);
        volatile Nvc46fControl *pUserd = (volatile Nvc46fControl *)pUserdCpu;
        NvU32 n = 0, put, gpEntry0, gpEntry1;
        NvU64 pbVA = g_grChanCache[gpuInstance].bufGpuVA;
        NvU64 fenceVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_THREADS_FENCE_OFF;

        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SET_OBJECT, 1);
        pb[n++] = TURING_COMPUTE_A;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SET_SHADER_SHARED_MEMORY_WINDOW_A, 2);
        pb[n++] = 0;
        pb[n++] = 0xFE000000;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SET_SHADER_LOCAL_MEMORY_WINDOW_A, 2);
        pb[n++] = 0;
        pb[n++] = 0xFF000000;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_INVALIDATE_SKED_CACHES, 1);
        pb[n++] = 0;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SEND_PCAS_A, 1);
        pb[n++] = (NvU32)(pOut->qmdVA >> 8);
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SEND_SIGNALING_PCAS_B, 1);
        pb[n++] = DRF_DEF(C5C0, _SEND_SIGNALING_PCAS_B, _INVALIDATE, _TRUE) |
                  DRF_DEF(C5C0, _SEND_SIGNALING_PCAS_B, _SCHEDULE, _TRUE);
        pb[n++] = ECLIPSE_PUSH_HDR(0, NVC46F_SEM_ADDR_LO, 5);
        pb[n++] = NvU64_LO32(fenceVA);
        pb[n++] = DRF_NUM(C46F, _SEM_ADDR_HI, _OFFSET, NvU64_HI32(fenceVA));
        pb[n++] = ECLIPSE_THREADS_FENCE_PAYLOAD;
        pb[n++] = 0;
        pb[n++] = DRF_DEF(C46F, _SEM_EXECUTE, _OPERATION, _RELEASE) |
                  DRF_DEF(C46F, _SEM_EXECUTE, _RELEASE_WFI, _DIS) |
                  DRF_DEF(C46F, _SEM_EXECUTE, _PAYLOAD_SIZE, _32BIT);
        pOut->pushDwords = n;

        put = pUserd->GPPut;
        gpEntry0 = DRF_DEF(906F, _GP_ENTRY0, _NO_CONTEXT_SWITCH, _FALSE) |
                   DRF_NUM(906F, _GP_ENTRY0, _GET, NvU64_LO32(pbVA) >> 2);
        gpEntry1 = DRF_NUM(906F, _GP_ENTRY1, _GET_HI, NvU64_HI32(pbVA)) |
                   DRF_NUM(906F, _GP_ENTRY1, _LENGTH, n) |
                   DRF_DEF(906F, _GP_ENTRY1, _LEVEL, _MAIN);
        gp[(put % ECLIPSE_CHAN_GPFIFO_ENTRIES) * 2 + 0] = gpEntry0;
        gp[(put % ECLIPSE_CHAN_GPFIFO_ENTRIES) * 2 + 1] = gpEntry1;
        osFlushCpuWriteCombineBuffer();

        pUserd->GPPut = put + 1;
        osFlushCpuWriteCombineBuffer();

        status = kbusFlushPcieForBar0Doorbell_HAL(pGpu, GPU_GET_KERNEL_BUS(pGpu));
        if (status == NV_OK)
            status = kfifoUpdateUsermodeDoorbell_HAL(pGpu, pKernelFifo,
                                                     pOut->workToken);
        pOut->submitStatus = status;
        nv_printf(0, "[eclipse-rm-trace] step21: launch (%u dw, GPPut=%u) -> 0x%x qmd=0x%llx prog=0x%llx out=0x%llx\n",
                  n, put + 1, pOut->submitStatus, pOut->qmdVA, pOut->kernelVA, pOut->outVA);
        if (status != NV_OK) goto report;
    }

    /* 6. Poll fence + RELEASE0, then verify all 32 per-thread results. */
    {
        volatile NvU32 *pSem = (volatile NvU32 *)(pBufCpu + ECLIPSE_THREADS_SEM_OFF);
        volatile NvU32 *pFence = (volatile NvU32 *)(pBufCpu + ECLIPSE_THREADS_FENCE_OFF);
        volatile NvU32 *pRes = (volatile NvU32 *)(pBufCpu + ECLIPSE_THREADS_OUT_OFF);
        NvU32 i;
        for (i = 0; i < ECLIPSE_LAUNCH_POLL_MS2; i++)
        {
            if (pOut->fenceStatus != NV_OK && *pFence == ECLIPSE_THREADS_FENCE_PAYLOAD)
            {
                pOut->fenceStatus = NV_OK;
                pOut->fenceIters = i;
            }
            if (pOut->semStatus != NV_OK && *pSem == ECLIPSE_THREADS_SEM_PAYLOAD)
            {
                pOut->semStatus = NV_OK;
                pOut->semIters = i;
            }
            if (pOut->fenceStatus == NV_OK && pOut->semStatus == NV_OK)
                break;
            os_delay_us(1000);
        }
        if (pOut->fenceStatus != NV_OK) { pOut->fenceStatus = NV_ERR_TIMEOUT; pOut->fenceIters = i; }
        if (pOut->semStatus != NV_OK)   { pOut->semStatus = NV_ERR_TIMEOUT;   pOut->semIters = i; }

        pOut->matchCount = 0;
        for (i = 0; i < 32; i++)
        {
            NvU32 v = pRes[i];
            if (v == 3u * i + 7u)
            {
                pOut->matchCount++;
            }
            else if (pOut->firstBadIdx == 0xFFFFFFFF)
            {
                pOut->firstBadIdx = i;
                pOut->firstBadVal = v;
            }
        }
        pOut->verifyStatus = (pOut->matchCount == 32) ? NV_OK : NV_ERR_INVALID_DATA;
        nv_printf(0, "[eclipse-rm-trace] step21: fence 0x%x (@%u ms) sem 0x%x (@%u ms) verify 0x%x (%u/32, firstBad=%u val=0x%x)\n",
                  pOut->fenceStatus, pOut->fenceIters, pOut->semStatus, pOut->semIters,
                  pOut->verifyStatus, pOut->matchCount, pOut->firstBadIdx, pOut->firstBadVal);
    }

report:
    if (pBufCpu != NULL)
        memmgrMemDescEndTransfer(pMemoryManager, pBufMemDesc, TRANSFER_FLAGS_NONE);
    if (pUserdCpu != NULL)
        memmgrMemDescEndTransfer(pMemoryManager, pUserdMemDesc, userdFlags);

    if (pOut->semStatus == NV_OK && pOut->verifyStatus == NV_OK)
    {
        portMemCopy(&g_grThreadsCache, sizeof(g_grThreadsCache), pOut, sizeof(*pOut));
        g_grThreadsDone = NV_TRUE;
    }

    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return NV_OK; /* per-stage statuses carry any failure */
}

/*
 * Step-22: CHIP-SCALE parallel compute -- 68 CTAs x 32 threads = 2176
 * threads across all 34 SMs (two waves), each computing its global ID and
 * storing its own result: out[gid] = gid*3 + 7, gid = ctaid*32 + tid.
 * Zero new instruction forms vs step21: adds a second S2R (SR_CTAID.X =
 * idx 37, corpus-verbatim) on write-barrier 1 and one more IMAD that
 * waits on BOTH barriers (mask 0b11). The QMD is the proven step21 QMD
 * with CTA_RASTER_WIDTH = 68. CPU verifies all 2176 output dwords --
 * results only a correct chip-wide dispatch can produce (SM/CTA
 * scheduling order is irrelevant: each thread owns its slot).
 */
#define ECLIPSE_GRID_KERNEL_OFF 0x1600
#define ECLIPSE_GRID_QMD_OFF    0x2400
#define ECLIPSE_GRID_OUT_OFF    0x4000   /* 68*32 dwords = 8704 B */
#define ECLIPSE_GRID_CTAS       68
#define ECLIPSE_GRID_THREADS    (ECLIPSE_GRID_CTAS * 32)
#define ECLIPSE_GRID_SEM_OFF    0x8300
#define ECLIPSE_GRID_SEM_PAYLOAD 0x5A55C0D4
#define ECLIPSE_GRID_FENCE_OFF  0x8340
#define ECLIPSE_GRID_FENCE_PAYLOAD 0xFE7C4ED4

/* SM75, 16 instructions; patch dwords 9 (out_lo) and 13 (out_hi).
 *   S2R R0, SR_TID.X (wr0) ; S2R R1, SR_CTAID.X (wr1)
 *   MOV R2/R3, out ; MOV R9, 7
 *   IMAD R0, R1, 32, R0   (wait b0+b1)  gid
 *   IMAD R8, R0, 3, R9 ; IMAD.WIDE.U32 R2, R0, 4, R2
 *   STG.E.SYS [R2], R8 ; EXIT ; NOP pad                    */
static const NvU32 g_sm75GridKernel[64] = {
    0x00007919, 0x00000000, 0x00002100, 0x000e0200,
    0x00017919, 0x00000000, 0x00002500, 0x000e4200,
    0x00027802, 0xDEAD0000, 0x00000f00, 0x000fc400,
    0x00037802, 0x00000000, 0x00000f00, 0x000fc400,
    0x00097802, 0x00000007, 0x00000f00, 0x000fc400,
    0x01007824, 0x00000020, 0x078e0200, 0x003fca00,
    0x00087824, 0x00000003, 0x078e0209, 0x000fca00,
    0x00027825, 0x00000004, 0x078e0002, 0x000fca00,
    0x02007386, 0x00000008, 0x0010e900, 0x000fc400,
    0x0000794d, 0x00000000, 0x03800000, 0x000fea00,
    0x00007918, 0x00000000, 0x00000000, 0x000fc000,
    0x00007918, 0x00000000, 0x00000000, 0x000fc000,
    0x00007918, 0x00000000, 0x00000000, 0x000fc000,
    0x00007918, 0x00000000, 0x00000000, 0x000fc000,
    0x00007918, 0x00000000, 0x00000000, 0x000fc000,
    0x00007918, 0x00000000, 0x00000000, 0x000fc000,
};

static EclipseGrThreads g_grGridCache;
static NvBool g_grGridDone = NV_FALSE;

NV_STATUS eclipse_rm_step22(NvU32 gpuInstance, EclipseGrThreads *pOut)
{
    OBJGPU *pGpu;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    KernelChannel *pKernelChannel = NULL;
    KernelFifo *pKernelFifo;
    MemoryManager *pMemoryManager;
    Memory *pBufMemory = NULL;
    MEMORY_DESCRIPTOR *pBufMemDesc = NULL;
    MEMORY_DESCRIPTOR *pUserdMemDesc = NULL;
    NvU8 *pBufCpu = NULL;
    NvU8 *pUserdCpu = NULL;
    NvU32 userdFlags = TRANSFER_FLAGS_USE_BAR1 |
                       TRANSFER_FLAGS_SHADOW_ALLOC |
                       TRANSFER_FLAGS_SHADOW_INIT_MEM;

    if (pOut == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    if (eclipseDemoForeignGpu(gpuInstance, "step22"))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    if (g_grGridDone)
    {
        portMemCopy(pOut, sizeof(*pOut), &g_grGridCache, sizeof(g_grGridCache));
        return NV_OK;
    }
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->lookupStatus = 0xFFFFFFFF;
    pOut->mapStatus    = 0xFFFFFFFF;
    pOut->tokenStatus  = 0xFFFFFFFF;
    pOut->submitStatus = 0xFFFFFFFF;
    pOut->fenceStatus  = 0xFFFFFFFF;
    pOut->semStatus    = 0xFFFFFFFF;
    pOut->verifyStatus = 0xFFFFFFFF;
    pOut->firstBadIdx  = 0xFFFFFFFF;

    if (!g_grChanDone[gpuInstance])
    {
        return NV_ERR_INVALID_STATE; /* run step17 first */
    }

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pKernelFifo = GPU_GET_KERNEL_FIFO(pGpu);
    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);

    /* 1. Locate channel/buffer/USERD. */
    {
        NvU32 subdevInst;
        status = serverGetClientUnderLock(&g_resServ, g_grAllocCache[gpuInstance].hClient, &pRsClient);
        if (status == NV_OK)
            status = CliGetKernelChannel(pRsClient, g_grChanCache[gpuInstance].hChannel, &pKernelChannel);
        if (status == NV_OK)
            status = memGetByHandle(pRsClient, g_grChanCache[gpuInstance].hPhysBuf, &pBufMemory);
        if (status == NV_OK)
        {
            pBufMemDesc = pBufMemory->pMemDesc;
            subdevInst = gpumgrGetSubDeviceInstanceFromGpu(pGpu);
            pUserdMemDesc = pKernelChannel->pUserdSubDeviceMemDesc[subdevInst];
            if (pBufMemDesc == NULL || pUserdMemDesc == NULL)
                status = NV_ERR_INVALID_STATE;
        }
        pOut->lookupStatus = status;
        if (status != NV_OK) goto report;
    }

    /* 2. CPU maps. */
    {
        pBufCpu = memmgrMemDescBeginTransfer(pMemoryManager, pBufMemDesc, TRANSFER_FLAGS_NONE);
        pUserdCpu = memmgrMemDescBeginTransfer(pMemoryManager, pUserdMemDesc, userdFlags);
        pOut->mapStatus = (pBufCpu != NULL && pUserdCpu != NULL) ? NV_OK : NV_ERR_GENERIC;
        if (pOut->mapStatus != NV_OK) goto report;
    }

    pOut->kernelVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_GRID_KERNEL_OFF;
    pOut->qmdVA    = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_GRID_QMD_OFF;
    pOut->outVA    = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_GRID_OUT_OFF;

    /* 3. Patch + write the kernel; zero out[]; build the QMD (width 68). */
    {
        NvU32 kern[64];
        NvU32 *qmd = (NvU32 *)(pBufCpu + ECLIPSE_GRID_QMD_OFF);
        NvU64 semVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_GRID_SEM_OFF;
        NvU32 i;
        portMemCopy(kern, sizeof(kern), g_sm75GridKernel, sizeof(g_sm75GridKernel));
        kern[9]  = NvU64_LO32(pOut->outVA);
        kern[13] = NvU64_HI32(pOut->outVA);
        portMemCopy(pBufCpu + ECLIPSE_GRID_KERNEL_OFF, sizeof(kern), kern, sizeof(kern));
        for (i = 0; i < ECLIPSE_GRID_THREADS; i++)
            ((volatile NvU32 *)(pBufCpu + ECLIPSE_GRID_OUT_OFF))[i] = 0;
        *(volatile NvU32 *)(pBufCpu + ECLIPSE_GRID_SEM_OFF) = 0;
        *(volatile NvU32 *)(pBufCpu + ECLIPSE_GRID_FENCE_OFF) = 0;

        portMemSet(qmd, 0, 256);
        QMD_SET(qmd, QMDF_QMD_MAJOR_VERSION, 2);
        QMD_SET(qmd, QMDF_QMD_VERSION, 2);
        QMD_SET(qmd, QMDF_API_VISIBLE_CALL_LIMIT, 1);
        QMD_SET(qmd, QMDF_SAMPLER_INDEX, 0);
        QMD_SET(qmd, QMDF_SM_GLOBAL_CACHING_ENABLE, 1);
        QMD_SET(qmd, QMDF_CTA_RASTER_WIDTH, ECLIPSE_GRID_CTAS);
        QMD_SET(qmd, QMDF_CTA_RASTER_HEIGHT, 1);
        QMD_SET(qmd, QMDF_CTA_RASTER_DEPTH, 1);
        QMD_SET(qmd, QMDF_CTA_THREAD_DIMENSION0, 32);
        QMD_SET(qmd, QMDF_CTA_THREAD_DIMENSION1, 1);
        QMD_SET(qmd, QMDF_CTA_THREAD_DIMENSION2, 1);
        QMD_SET(qmd, QMDF_PROGRAM_ADDRESS_LOWER, (NvU32)(pOut->kernelVA & 0xFFFFFFFFu));
        QMD_SET(qmd, QMDF_PROGRAM_ADDRESS_UPPER, (NvU32)(pOut->kernelVA >> 32));
        QMD_SET(qmd, QMDF_REGISTER_COUNT_V, ECLIPSE_LAUNCH_REG_COUNT);
        QMD_SET(qmd, QMDF_MIN_SM_CONFIG_SHMEM, 9);
        QMD_SET(qmd, QMDF_TARGET_SM_CONFIG_SHMEM, 9);
        QMD_SET(qmd, QMDF_MAX_SM_CONFIG_SHMEM, 17);
        QMD_SET(qmd, QMDF_CWD_MEMBAR_TYPE, 1);
        QMD_SET(qmd, QMDF_RELEASE_MEMBAR_TYPE, 1);
        QMD_SET(qmd, QMDF_SEMAPHORE_RELEASE_ENABLE0, 1);
        QMD_SET(qmd, QMDF_RELEASE0_ADDRESS_LOWER, (NvU32)(semVA & 0xFFFFFFFFu));
        QMD_SET(qmd, QMDF_RELEASE0_ADDRESS_UPPER, (NvU32)(semVA >> 32));
        QMD_SET(qmd, QMDF_RELEASE0_STRUCTURE_SIZE, 1);
        QMD_SET(qmd, QMDF_RELEASE0_PAYLOAD, ECLIPSE_GRID_SEM_PAYLOAD);
        osFlushCpuWriteCombineBuffer();
    }

    /* 4. Token. */
    {
        pOut->tokenStatus = kfifoGenerateWorkSubmitToken(pGpu, pKernelFifo,
                                                         pKernelChannel,
                                                         &pOut->workToken, NV_TRUE);
        pOut->runlistId = kchannelGetRunlistId(pKernelChannel);
        if (pOut->tokenStatus != NV_OK) goto report;
    }

    /* 5. Launch. */
    {
        volatile NvU32 *pb = (volatile NvU32 *)pBufCpu;
        volatile NvU32 *gp = (volatile NvU32 *)(pBufCpu + ECLIPSE_CHAN_GPFIFO_OFF);
        volatile Nvc46fControl *pUserd = (volatile Nvc46fControl *)pUserdCpu;
        NvU32 n = 0, put, gpEntry0, gpEntry1;
        NvU64 pbVA = g_grChanCache[gpuInstance].bufGpuVA;
        NvU64 fenceVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_GRID_FENCE_OFF;

        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SET_OBJECT, 1);
        pb[n++] = TURING_COMPUTE_A;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SET_SHADER_SHARED_MEMORY_WINDOW_A, 2);
        pb[n++] = 0;
        pb[n++] = 0xFE000000;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SET_SHADER_LOCAL_MEMORY_WINDOW_A, 2);
        pb[n++] = 0;
        pb[n++] = 0xFF000000;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_INVALIDATE_SKED_CACHES, 1);
        pb[n++] = 0;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SEND_PCAS_A, 1);
        pb[n++] = (NvU32)(pOut->qmdVA >> 8);
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SEND_SIGNALING_PCAS_B, 1);
        pb[n++] = DRF_DEF(C5C0, _SEND_SIGNALING_PCAS_B, _INVALIDATE, _TRUE) |
                  DRF_DEF(C5C0, _SEND_SIGNALING_PCAS_B, _SCHEDULE, _TRUE);
        pb[n++] = ECLIPSE_PUSH_HDR(0, NVC46F_SEM_ADDR_LO, 5);
        pb[n++] = NvU64_LO32(fenceVA);
        pb[n++] = DRF_NUM(C46F, _SEM_ADDR_HI, _OFFSET, NvU64_HI32(fenceVA));
        pb[n++] = ECLIPSE_GRID_FENCE_PAYLOAD;
        pb[n++] = 0;
        pb[n++] = DRF_DEF(C46F, _SEM_EXECUTE, _OPERATION, _RELEASE) |
                  DRF_DEF(C46F, _SEM_EXECUTE, _RELEASE_WFI, _DIS) |
                  DRF_DEF(C46F, _SEM_EXECUTE, _PAYLOAD_SIZE, _32BIT);
        pOut->pushDwords = n;

        put = pUserd->GPPut;
        gpEntry0 = DRF_DEF(906F, _GP_ENTRY0, _NO_CONTEXT_SWITCH, _FALSE) |
                   DRF_NUM(906F, _GP_ENTRY0, _GET, NvU64_LO32(pbVA) >> 2);
        gpEntry1 = DRF_NUM(906F, _GP_ENTRY1, _GET_HI, NvU64_HI32(pbVA)) |
                   DRF_NUM(906F, _GP_ENTRY1, _LENGTH, n) |
                   DRF_DEF(906F, _GP_ENTRY1, _LEVEL, _MAIN);
        gp[(put % ECLIPSE_CHAN_GPFIFO_ENTRIES) * 2 + 0] = gpEntry0;
        gp[(put % ECLIPSE_CHAN_GPFIFO_ENTRIES) * 2 + 1] = gpEntry1;
        osFlushCpuWriteCombineBuffer();

        pUserd->GPPut = put + 1;
        osFlushCpuWriteCombineBuffer();

        status = kbusFlushPcieForBar0Doorbell_HAL(pGpu, GPU_GET_KERNEL_BUS(pGpu));
        if (status == NV_OK)
            status = kfifoUpdateUsermodeDoorbell_HAL(pGpu, pKernelFifo,
                                                     pOut->workToken);
        pOut->submitStatus = status;
        nv_printf(0, "[eclipse-rm-trace] step22: launch (%u dw, GPPut=%u) -> 0x%x qmd=0x%llx prog=0x%llx out=0x%llx (%u CTAs)\n",
                  n, put + 1, pOut->submitStatus, pOut->qmdVA, pOut->kernelVA, pOut->outVA,
                  (NvU32)ECLIPSE_GRID_CTAS);
        if (status != NV_OK) goto report;
    }

    /* 6. Poll fence + RELEASE0, then verify all 2176 results. */
    {
        volatile NvU32 *pSem = (volatile NvU32 *)(pBufCpu + ECLIPSE_GRID_SEM_OFF);
        volatile NvU32 *pFence = (volatile NvU32 *)(pBufCpu + ECLIPSE_GRID_FENCE_OFF);
        volatile NvU32 *pRes = (volatile NvU32 *)(pBufCpu + ECLIPSE_GRID_OUT_OFF);
        NvU32 i;
        for (i = 0; i < ECLIPSE_LAUNCH_POLL_MS2; i++)
        {
            if (pOut->fenceStatus != NV_OK && *pFence == ECLIPSE_GRID_FENCE_PAYLOAD)
            {
                pOut->fenceStatus = NV_OK;
                pOut->fenceIters = i;
            }
            if (pOut->semStatus != NV_OK && *pSem == ECLIPSE_GRID_SEM_PAYLOAD)
            {
                pOut->semStatus = NV_OK;
                pOut->semIters = i;
            }
            if (pOut->fenceStatus == NV_OK && pOut->semStatus == NV_OK)
                break;
            os_delay_us(1000);
        }
        if (pOut->fenceStatus != NV_OK) { pOut->fenceStatus = NV_ERR_TIMEOUT; pOut->fenceIters = i; }
        if (pOut->semStatus != NV_OK)   { pOut->semStatus = NV_ERR_TIMEOUT;   pOut->semIters = i; }

        pOut->matchCount = 0;
        for (i = 0; i < ECLIPSE_GRID_THREADS; i++)
        {
            NvU32 v = pRes[i];
            if (v == 3u * i + 7u)
            {
                pOut->matchCount++;
            }
            else if (pOut->firstBadIdx == 0xFFFFFFFF)
            {
                pOut->firstBadIdx = i;
                pOut->firstBadVal = v;
            }
        }
        pOut->verifyStatus = (pOut->matchCount == ECLIPSE_GRID_THREADS)
                                 ? NV_OK : NV_ERR_INVALID_DATA;
        nv_printf(0, "[eclipse-rm-trace] step22: fence 0x%x (@%u ms) sem 0x%x (@%u ms) verify 0x%x (%u/%u, firstBad=%u val=0x%x)\n",
                  pOut->fenceStatus, pOut->fenceIters, pOut->semStatus, pOut->semIters,
                  pOut->verifyStatus, pOut->matchCount, (NvU32)ECLIPSE_GRID_THREADS,
                  pOut->firstBadIdx, pOut->firstBadVal);
    }

report:
    if (pBufCpu != NULL)
        memmgrMemDescEndTransfer(pMemoryManager, pBufMemDesc, TRANSFER_FLAGS_NONE);
    if (pUserdCpu != NULL)
        memmgrMemDescEndTransfer(pMemoryManager, pUserdMemDesc, userdFlags);

    if (pOut->semStatus == NV_OK && pOut->verifyStatus == NV_OK)
    {
        portMemCopy(&g_grGridCache, sizeof(g_grGridCache), pOut, sizeof(*pOut));
        g_grGridDone = NV_TRUE;
    }

    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return NV_OK; /* per-stage statuses carry any failure */
}

/*
 * Step-23: the load-compute-store canon -- integer SAXPY. Each of 32
 * threads loads x[tid] and y[tid] from two GPU arrays, computes
 * y[tid] = a*x[tid] + y[tid], and stores it back. This is the first
 * kernel that READS from memory (global loads) rather than only writing:
 * the missing third of the fundamental GPU compute pattern.
 *
 * The one new instruction form vs step22 is LDG.E.SYS Rd,[Ra] (global
 * load, GPR-addressed). Its low word is validated bit-exactly against
 * three CuAssembler sm_75 corpus instances (opcode 0x381 -- the form real
 * nvdisasm emits for [Rn] addressing, not NAK's 0x981 uniform-base path);
 * the high/control word carries the .E (64-bit address, bit 72) and .SYS
 * scope bits, derived from the corpus CONSTANT/SYS/width deltas. Loads are
 * variable-latency, so each LDG sets a write barrier and the consuming
 * IMAD waits on both. IMAD Rd,Ra,Rb,Rc (register form) is corpus-verbatim;
 * everything else (S2R, IMAD.WIDE, STG, MOV-imm) is silicon-proven.
 *
 * Params (a, x base, y base) are patched into the SASS immediates (proven
 * in step20); CPU prefills x[i]=i and y[i]=100+i, so the expected result
 * is y[i] = 3*i + 100 + i = 4*i + 100 -- values only a correct
 * load->compute->store roundtrip produces. All 32 verified.
 */
#define ECLIPSE_SAXPY_KERNEL_OFF 0x1800
#define ECLIPSE_SAXPY_QMD_OFF    0x2600
#define ECLIPSE_SAXPY_X_OFF      0x5000   /* x[32] */
#define ECLIPSE_SAXPY_Y_OFF      0x5100   /* y[32] (also the output) */
#define ECLIPSE_SAXPY_DBGX_OFF   0x5200   /* debug: loaded x per thread */
#define ECLIPSE_SAXPY_DBGY_OFF   0x5300   /* debug: loaded y per thread */
#define ECLIPSE_SAXPY_A          3
#define ECLIPSE_SAXPY_SEM_OFF    0x8400
#define ECLIPSE_SAXPY_SEM_PAYLOAD 0x5A55C0D5
#define ECLIPSE_SAXPY_FENCE_OFF  0x8440
#define ECLIPSE_SAXPY_FENCE_PAYLOAD 0xFE7C4ED5

/* SM75 -- RUN #1 REPLAY (byte-exact), the empirical anchor.
 *
 * Three probe kernels in a row hung at their first LDG with mutually
 * inconsistent fault reports (VA 0x1_00000000 then 0x0), while stores
 * and ifetch always work. The ONLY kernel whose loads ever COMPLETED on
 * this silicon is run #1 (5b131eb7): fence+RELEASE0 fired, y[] was
 * written (zeros). So: replay run #1's 16 instructions VERBATIM -- same
 * bytes, same patch slots, same QMD -- and only make the CPU seeds more
 * diagnostic. Outcomes: (a) completes with y=3x+y -> SAXPY done;
 * (b) completes with zeros -> loads execute but sysmem reads are
 * incoherent -> stage data in VRAM next; (c) hangs -> the environment
 * (not the kernel) changed since run #1 and the hunt moves there.
 *
 * y[i] signatures (x seeded 0x1000+i, y seeded 100+i, a=3):
 *   0x3064+4i = loads+IMAD+store all correct
 *   0         = loads executed but read zero (run #1''s result)
 *   0x1000+i  = store used stale R8 (pre-IMAD load value)
 *   100+i     = store never landed
 * Patched dwords: 5=a, 9=x_lo, 13=x_hi, 17=y_lo, 21=y_hi.
 *   S2R R0 (wr0); MOV R4,a; MOV R2,x_lo; MOV R3,x_hi; MOV R6,y_lo;
 *   MOV R7,y_hi; IMAD.WIDE R2,R0,4,R2 (wait0); IMAD.WIDE R6,R0,4,R6
 *   (wait0); LDG.E.SYS R8,[R2] (wr1); LDG.E.SYS R9,[R6] (wr2);
 *   IMAD R8,R8,R4,R9 (wait1+2); STG.E.SYS [R6],R8; EXIT; NOP pad     */
static const NvU32 g_sm75SaxpyKernel[80] = {
    0x00007919, 0x00000000, 0x00002100, 0x000e0200, /* 0  S2R R0,SR_TID.X (wr0)         */
    0x00047802, 0xAAAA0000, 0x00000f00, 0x000fc400, /* 1  MOV R4, a      [patch 5]      */
    0x00027802, 0xBBBB0000, 0x00000f00, 0x000fc400, /* 2  MOV R2, x_lo   [patch 9]      */
    0x00037802, 0x00000000, 0x00000f00, 0x000fc400, /* 3  MOV R3, x_hi   [patch 13]     */
    0x00067802, 0xCCCC0000, 0x00000f00, 0x000fc400, /* 4  MOV R6, y_lo   [patch 17]     */
    0x00077802, 0x00000000, 0x00000f00, 0x000fc400, /* 5  MOV R7, y_hi   [patch 21]     */
    0x00027825, 0x00000004, 0x078e0002, 0x001fc800, /* 6  IMAD.WIDE R2,R0,4,R2 (wait 0) */
    0x00067825, 0x00000004, 0x078e0006, 0x001fc800, /* 7  IMAD.WIDE R6,R0,4,R6 (wait 0) */
    0x02087381, 0x00000000, 0x001ee900, 0x000e4400, /* 8  LDG.E.SYS R8,[R2] (wr1)       */
    0x06097381, 0x00000000, 0x001ee900, 0x000e8400, /* 9  LDG.E.SYS R9,[R6] (wr2)       */
    0x08087224, 0x00000004, 0x078e0209, 0x006fd000, /* 10 IMAD R8,R8,R4,R9 (wait 1+2, DELAY 8)
        THE FINAL FIX: the replay boot proved the loads read correct
        sysmem data (y[i] came back = x[i] exactly) and the only failure
        was this IMAD's result not being in R8 when the STG read it 4
        cycles later -- the SM75 6-cycle integer-ALU latency law, in its
        true home. run #1's famous "loads returned zero" was x[0]=0 seed
        + this same stale-R8 store all along; no coherence problem ever
        existed. Delay 4 -> 8.                                          */
    0x06007386, 0x00000008, 0x0010e900, 0x000fc400, /* 11 STG.E.SYS [R6],R8             */
    0x0000794d, 0x00000000, 0x03800000, 0x000fea00, /* 12 EXIT                          */
    0x00007918, 0x00000000, 0x00000000, 0x000fc000, /* 13 NOP                           */
    0x00007918, 0x00000000, 0x00000000, 0x000fc000, /* 14 NOP                           */
    0x00007918, 0x00000000, 0x00000000, 0x000fc000, /* 15 NOP                           */
    0x00007918, 0x00000000, 0x00000000, 0x000fc000, /* 16 NOP                           */
    0x00007918, 0x00000000, 0x00000000, 0x000fc000, /* 17 NOP                           */
    0x00007918, 0x00000000, 0x00000000, 0x000fc000, /* 18 NOP                           */
    0x00007918, 0x00000000, 0x00000000, 0x000fc000, /* 19 NOP                           */
};

static EclipseGrThreads g_grSaxpyCache;
static NvBool g_grSaxpyDone = NV_FALSE;

/* A dedicated GPU_CACHEABLE=YES sysmem buffer the SM can actually READ.
 * The default sysmem alloc is GPU_CACHEABLE=NO (mem_mgr_gm107.c: "the GPU
 * cache is not sysmem coherent"), which is why SM data loads from the main
 * channel buffer fault/hang while stores and ifetch work. Allocated once,
 * under the API lock only (allocation asserts the GPU lock is NOT held),
 * and mapped into the compute VAS. */
static NvU64  g_saxpyCacheableVA = 0;
static NvU32  g_saxpyCacheableHandle = 0;
static NvBool g_saxpyCacheableDone = NV_FALSE;
#define ECLIPSE_SAXPY_CACHEABLE_SIZE 0x1000

NV_STATUS eclipse_rm_step23(NvU32 gpuInstance, EclipseGrThreads *pOut)
{
    OBJGPU *pGpu;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    KernelChannel *pKernelChannel = NULL;
    KernelFifo *pKernelFifo;
    MemoryManager *pMemoryManager;
    Memory *pBufMemory = NULL;
    MEMORY_DESCRIPTOR *pBufMemDesc = NULL;
    MEMORY_DESCRIPTOR *pUserdMemDesc = NULL;
    Memory *pCacheMemory = NULL;
    MEMORY_DESCRIPTOR *pCacheMemDesc = NULL;
    NvU8 *pBufCpu = NULL;
    NvU8 *pUserdCpu = NULL;
    NvU8 *pCacheCpu = NULL;
    NvU32 userdFlags = TRANSFER_FLAGS_USE_BAR1 |
                       TRANSFER_FLAGS_SHADOW_ALLOC |
                       TRANSFER_FLAGS_SHADOW_INIT_MEM;

    if (pOut == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    if (eclipseDemoForeignGpu(gpuInstance, "step23"))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    if (g_grSaxpyDone)
    {
        portMemCopy(pOut, sizeof(*pOut), &g_grSaxpyCache, sizeof(g_grSaxpyCache));
        return NV_OK;
    }
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->faultCtrlStatus = 0xFFFFFFFF; /* not queried */
    pOut->lookupStatus = 0xFFFFFFFF;
    pOut->mapStatus    = 0xFFFFFFFF;
    pOut->tokenStatus  = 0xFFFFFFFF;
    pOut->submitStatus = 0xFFFFFFFF;
    pOut->fenceStatus  = 0xFFFFFFFF;
    pOut->semStatus    = 0xFFFFFFFF;
    pOut->verifyStatus = 0xFFFFFFFF;
    pOut->firstBadIdx  = 0xFFFFFFFF;

    if (!g_grChanDone[gpuInstance])
    {
        return NV_ERR_INVALID_STATE; /* run step17 first */
    }

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    /* DISABLED (was the load-fault poison): mapping this buffer into the
     * LIVE compute VAS at runtime via NV50_MEMORY_VIRTUAL+Map, without a
     * GMMU TLB invalidate, left stale TLB state so EVERY subsequent SM
     * global LOAD faulted (MMU_FAULT_QUEUED) -- even loads from the main
     * channel buffer, which stores reach fine. run #1 (no such alloc)
     * loaded from the main buffer without faulting. Re-enable only paired
     * with an explicit GMMU invalidate. */
    if (0 && !g_saxpyCacheableDone)
    {
        RM_API *pAlloc = rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL);
        RsClient *pAllocClient = NULL;
        NvU32 hPhys = 0, hVirt = 0;
        NV_STATUS as = serverGetClientUnderLock(&g_resServ, g_grAllocCache[gpuInstance].hClient, &pAllocClient);
        if (as == NV_OK)
        {
            NV_MEMORY_ALLOCATION_PARAMS mp;
            portMemSet(&mp, 0, sizeof(mp));
            mp.owner = HEAP_OWNER_RM_CLIENT_GENERIC;
            mp.type  = NVOS32_TYPE_IMAGE;
            mp.size  = ECLIPSE_SAXPY_CACHEABLE_SIZE;
            mp.attr  = DRF_DEF(OS32, _ATTR, _LOCATION, _PCI);
            mp.attr2 = DRF_DEF(OS32, _ATTR2, _GPU_CACHEABLE, _YES);
            as = clientGenResourceHandle(pAllocClient, &hPhys);
            if (as == NV_OK)
                as = pAlloc->AllocWithHandle(pAlloc, g_grAllocCache[gpuInstance].hClient,
                                             g_grAllocCache[gpuInstance].hDevice, hPhys,
                                             NV01_MEMORY_SYSTEM, &mp, sizeof(mp));
        }
        if (as == NV_OK)
        {
            NV_MEMORY_ALLOCATION_PARAMS mp;
            portMemSet(&mp, 0, sizeof(mp));
            mp.owner = HEAP_OWNER_RM_CLIENT_GENERIC;
            mp.type  = NVOS32_TYPE_IMAGE;
            mp.size  = ECLIPSE_SAXPY_CACHEABLE_SIZE;
            mp.attr  = DRF_DEF(OS32, _ATTR, _LOCATION, _PCI);
            mp.flags = NVOS32_ALLOC_FLAGS_VIRTUAL;
            mp.hVASpace = g_grAllocCache[gpuInstance].hVas;
            as = clientGenResourceHandle(pAllocClient, &hVirt);
            if (as == NV_OK)
                as = pAlloc->AllocWithHandle(pAlloc, g_grAllocCache[gpuInstance].hClient,
                                             g_grAllocCache[gpuInstance].hDevice, hVirt,
                                             NV50_MEMORY_VIRTUAL, &mp, sizeof(mp));
        }
        if (as == NV_OK)
            as = eclipseRmApiMapDma(pAlloc, g_grAllocCache[gpuInstance].hClient, g_grAllocCache[gpuInstance].hDevice,
                             hVirt, hPhys, 0, ECLIPSE_SAXPY_CACHEABLE_SIZE,
                             NV04_MAP_MEMORY_FLAGS_NONE, &g_saxpyCacheableVA);
        nv_printf(0, "[eclipse-rm-trace] step23: cacheable buf alloc -> 0x%x hPhys=0x%x VA=0x%llx\n",
                  as, hPhys, g_saxpyCacheableVA);
        if (as == NV_OK)
        {
            g_saxpyCacheableHandle = hPhys;
            g_saxpyCacheableDone = NV_TRUE;
        }
    }

    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pKernelFifo = GPU_GET_KERNEL_FIFO(pGpu);
    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);

    /* 1. Locate channel/buffer/USERD. */
    {
        NvU32 subdevInst;
        status = serverGetClientUnderLock(&g_resServ, g_grAllocCache[gpuInstance].hClient, &pRsClient);
        if (status == NV_OK)
            status = CliGetKernelChannel(pRsClient, g_grChanCache[gpuInstance].hChannel, &pKernelChannel);
        if (status == NV_OK)
            status = memGetByHandle(pRsClient, g_grChanCache[gpuInstance].hPhysBuf, &pBufMemory);
        if (status == NV_OK)
        {
            pBufMemDesc = pBufMemory->pMemDesc;
            subdevInst = gpumgrGetSubDeviceInstanceFromGpu(pGpu);
            pUserdMemDesc = pKernelChannel->pUserdSubDeviceMemDesc[subdevInst];
            if (pBufMemDesc == NULL || pUserdMemDesc == NULL)
                status = NV_ERR_INVALID_STATE;
        }
        if (status == NV_OK && g_saxpyCacheableHandle != 0)
        {
            status = memGetByHandle(pRsClient, g_saxpyCacheableHandle, &pCacheMemory);
            if (status == NV_OK)
            {
                pCacheMemDesc = pCacheMemory->pMemDesc;
                if (pCacheMemDesc == NULL) status = NV_ERR_INVALID_STATE;
            }
        }
        pOut->lookupStatus = status;
        if (status != NV_OK) goto report;
    }

    /* 2. CPU maps (channel buffer, USERD, and the cacheable data buffer). */
    {
        pBufCpu = memmgrMemDescBeginTransfer(pMemoryManager, pBufMemDesc, TRANSFER_FLAGS_NONE);
        pUserdCpu = memmgrMemDescBeginTransfer(pMemoryManager, pUserdMemDesc, userdFlags);
        if (pCacheMemDesc != NULL)
            pCacheCpu = memmgrMemDescBeginTransfer(pMemoryManager, pCacheMemDesc, TRANSFER_FLAGS_NONE);
        pOut->mapStatus = (pBufCpu != NULL && pUserdCpu != NULL &&
                           (pCacheMemDesc == NULL || pCacheCpu != NULL)) ? NV_OK : NV_ERR_GENERIC;
        if (pOut->mapStatus != NV_OK) goto report;
    }

    pOut->kernelVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_SAXPY_KERNEL_OFF;
    pOut->qmdVA    = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_SAXPY_QMD_OFF;
    pOut->outVA    = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_SAXPY_Y_OFF;

    /* 3. Prefill x[i]=i, y[i]=100+i; patch a/x/y; build the QMD. */
    {
        /* MUST be >= g_sm75SaxpyKernel's length: portMemCopy is a silent
         * NO-OP (returns NULL, copies nothing) when srcSize > destSize, so
         * a kern[] smaller than the kernel array leaves it uninitialised
         * stack garbage -> the SM fetches garbage and the GSP RCs the
         * channel before a single instruction retires. This was THE step23
         * launch bug: the kernel grew from 64 to 80 dwords, kern[] didn't. */
        NvU32 kern[80];
        NvU32 *qmd = (NvU32 *)(pBufCpu + ECLIPSE_SAXPY_QMD_OFF);
        NvU64 semVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_SAXPY_SEM_OFF;
        NvU64 xVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_SAXPY_X_OFF;
        NvU64 yVA = pOut->outVA;
        NvU64 dxVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_SAXPY_DBGX_OFF;
        NvU64 dyVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_SAXPY_DBGY_OFF;
        volatile NvU32 *px = (volatile NvU32 *)(pBufCpu + ECLIPSE_SAXPY_X_OFF);
        volatile NvU32 *py = (volatile NvU32 *)(pBufCpu + ECLIPSE_SAXPY_Y_OFF);
        volatile NvU32 *pdx = (volatile NvU32 *)(pBufCpu + ECLIPSE_SAXPY_DBGX_OFF);
        volatile NvU32 *pdy = (volatile NvU32 *)(pBufCpu + ECLIPSE_SAXPY_DBGY_OFF);
        NvU32 i;
        (void)dxVA; (void)dyVA; (void)pdx; (void)pdy; (void)g_saxpyCacheableVA;
        /* run #1 replay seeds, made maximally diagnostic. y[i] signatures:
         * 0x3064+4i = full 3*x+y correct; 0 = loads executed but read
         * zero (run #1's original result); 0x1000+i = store used stale
         * pre-IMAD R8 (= the raw x load); 100+i = store never landed. */
        for (i = 0; i < 32; i++)
        {
            px[i] = 0x1000u + i;
            py[i] = 100u + i;
        }

        /* (cacheable buffer disabled -- see the alloc block.) */
        if (pCacheCpu != NULL)
        {
            volatile NvU32 *pc = (volatile NvU32 *)pCacheCpu;
            for (i = 0; i < 32; i++) pc[i] = 0x12340000u | i;
        }

        portMemCopy(kern, sizeof(kern), g_sm75SaxpyKernel, sizeof(g_sm75SaxpyKernel));
        /* run #1's exact patch map: a, then the x pair, then the y pair. */
        kern[5]  = (NvU32)ECLIPSE_SAXPY_A;      /* MOV R4, a      */
        kern[9]  = NvU64_LO32(xVA);             /* MOV R2, x lo   */
        kern[13] = NvU64_HI32(xVA);             /* MOV R3, x hi   */
        kern[17] = NvU64_LO32(yVA);             /* MOV R6, y lo   */
        kern[21] = NvU64_HI32(yVA);             /* MOV R7, y hi   */
        portMemCopy(pBufCpu + ECLIPSE_SAXPY_KERNEL_OFF, sizeof(kern), kern, sizeof(kern));
        /* Read back the patched immediates from the GPU-visible upload
         * (early print, survives capture truncation). */
        {
            volatile NvU32 *pk = (volatile NvU32 *)(pBufCpu + ECLIPSE_SAXPY_KERNEL_OFF);
            nv_printf(0, "[eclipse-rm-trace] step23 uploaded patches: dw5=0x%x dw9=0x%x dw13=0x%x dw17=0x%x dw21=0x%x (want a/x_lo/x_hi/y_lo/y_hi)\n",
                      pk[5], pk[9], pk[13], pk[17], pk[21]);
        }
        *(volatile NvU32 *)(pBufCpu + ECLIPSE_SAXPY_SEM_OFF) = 0;
        *(volatile NvU32 *)(pBufCpu + ECLIPSE_SAXPY_FENCE_OFF) = 0;

        portMemSet(qmd, 0, 256);
        QMD_SET(qmd, QMDF_QMD_MAJOR_VERSION, 2);
        QMD_SET(qmd, QMDF_QMD_VERSION, 2);
        QMD_SET(qmd, QMDF_API_VISIBLE_CALL_LIMIT, 1);
        QMD_SET(qmd, QMDF_SAMPLER_INDEX, 0);
        /* Exactly the proven QMD of run #1 / steps 19-22: caching enabled,
         * no invalidate bits. The MMU faults were never the QMD -- they
         * were a wild-address load (rd/ra swapped in the second LDG). */
        QMD_SET(qmd, QMDF_SM_GLOBAL_CACHING_ENABLE, 1);
        QMD_SET(qmd, QMDF_CTA_RASTER_WIDTH, 1);
        QMD_SET(qmd, QMDF_CTA_RASTER_HEIGHT, 1);
        QMD_SET(qmd, QMDF_CTA_RASTER_DEPTH, 1);
        QMD_SET(qmd, QMDF_CTA_THREAD_DIMENSION0, 32);
        QMD_SET(qmd, QMDF_CTA_THREAD_DIMENSION1, 1);
        QMD_SET(qmd, QMDF_CTA_THREAD_DIMENSION2, 1);
        QMD_SET(qmd, QMDF_PROGRAM_ADDRESS_LOWER, (NvU32)(pOut->kernelVA & 0xFFFFFFFFu));
        QMD_SET(qmd, QMDF_PROGRAM_ADDRESS_UPPER, (NvU32)(pOut->kernelVA >> 32));
        QMD_SET(qmd, QMDF_REGISTER_COUNT_V, ECLIPSE_LAUNCH_REG_COUNT);
        QMD_SET(qmd, QMDF_MIN_SM_CONFIG_SHMEM, 9);
        QMD_SET(qmd, QMDF_TARGET_SM_CONFIG_SHMEM, 9);
        QMD_SET(qmd, QMDF_MAX_SM_CONFIG_SHMEM, 17);
        QMD_SET(qmd, QMDF_CWD_MEMBAR_TYPE, 1);
        QMD_SET(qmd, QMDF_RELEASE_MEMBAR_TYPE, 1);
        QMD_SET(qmd, QMDF_SEMAPHORE_RELEASE_ENABLE0, 1);
        QMD_SET(qmd, QMDF_RELEASE0_ADDRESS_LOWER, (NvU32)(semVA & 0xFFFFFFFFu));
        QMD_SET(qmd, QMDF_RELEASE0_ADDRESS_UPPER, (NvU32)(semVA >> 32));
        QMD_SET(qmd, QMDF_RELEASE0_STRUCTURE_SIZE, 1);
        QMD_SET(qmd, QMDF_RELEASE0_PAYLOAD, ECLIPSE_SAXPY_SEM_PAYLOAD);
        osFlushCpuWriteCombineBuffer();
    }

    /* 4. Token. */
    {
        pOut->tokenStatus = kfifoGenerateWorkSubmitToken(pGpu, pKernelFifo,
                                                         pKernelChannel,
                                                         &pOut->workToken, NV_TRUE);
        pOut->runlistId = kchannelGetRunlistId(pKernelChannel);
        if (pOut->tokenStatus != NV_OK) goto report;
    }

    /* 5. Launch. */
    {
        volatile NvU32 *pb = (volatile NvU32 *)pBufCpu;
        volatile NvU32 *gp = (volatile NvU32 *)(pBufCpu + ECLIPSE_CHAN_GPFIFO_OFF);
        volatile Nvc46fControl *pUserd = (volatile Nvc46fControl *)pUserdCpu;
        NvU32 n = 0, put, gpEntry0, gpEntry1;
        NvU64 pbVA = g_grChanCache[gpuInstance].bufGpuVA;
        NvU64 fenceVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_SAXPY_FENCE_OFF;

        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SET_OBJECT, 1);
        pb[n++] = TURING_COMPUTE_A;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SET_SHADER_SHARED_MEMORY_WINDOW_A, 2);
        pb[n++] = 0;
        pb[n++] = 0xFE000000;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SET_SHADER_LOCAL_MEMORY_WINDOW_A, 2);
        pb[n++] = 0;
        pb[n++] = 0xFF000000;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_INVALIDATE_SKED_CACHES, 1);
        pb[n++] = 0;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SEND_PCAS_A, 1);
        pb[n++] = (NvU32)(pOut->qmdVA >> 8);
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SEND_SIGNALING_PCAS_B, 1);
        pb[n++] = DRF_DEF(C5C0, _SEND_SIGNALING_PCAS_B, _INVALIDATE, _TRUE) |
                  DRF_DEF(C5C0, _SEND_SIGNALING_PCAS_B, _SCHEDULE, _TRUE);
        pb[n++] = ECLIPSE_PUSH_HDR(0, NVC46F_SEM_ADDR_LO, 5);
        pb[n++] = NvU64_LO32(fenceVA);
        pb[n++] = DRF_NUM(C46F, _SEM_ADDR_HI, _OFFSET, NvU64_HI32(fenceVA));
        pb[n++] = ECLIPSE_SAXPY_FENCE_PAYLOAD;
        pb[n++] = 0;
        pb[n++] = DRF_DEF(C46F, _SEM_EXECUTE, _OPERATION, _RELEASE) |
                  DRF_DEF(C46F, _SEM_EXECUTE, _RELEASE_WFI, _DIS) |
                  DRF_DEF(C46F, _SEM_EXECUTE, _PAYLOAD_SIZE, _32BIT);
        pOut->pushDwords = n;

        put = pUserd->GPPut;
        gpEntry0 = DRF_DEF(906F, _GP_ENTRY0, _NO_CONTEXT_SWITCH, _FALSE) |
                   DRF_NUM(906F, _GP_ENTRY0, _GET, NvU64_LO32(pbVA) >> 2);
        gpEntry1 = DRF_NUM(906F, _GP_ENTRY1, _GET_HI, NvU64_HI32(pbVA)) |
                   DRF_NUM(906F, _GP_ENTRY1, _LENGTH, n) |
                   DRF_DEF(906F, _GP_ENTRY1, _LEVEL, _MAIN);
        gp[(put % ECLIPSE_CHAN_GPFIFO_ENTRIES) * 2 + 0] = gpEntry0;
        gp[(put % ECLIPSE_CHAN_GPFIFO_ENTRIES) * 2 + 1] = gpEntry1;
        osFlushCpuWriteCombineBuffer();

        pUserd->GPPut = put + 1;
        osFlushCpuWriteCombineBuffer();

        status = kbusFlushPcieForBar0Doorbell_HAL(pGpu, GPU_GET_KERNEL_BUS(pGpu));
        if (status == NV_OK)
            status = kfifoUpdateUsermodeDoorbell_HAL(pGpu, pKernelFifo,
                                                     pOut->workToken);
        pOut->submitStatus = status;
        nv_printf(0, "[eclipse-rm-trace] step23: launch (%u dw, GPPut=%u) -> 0x%x qmd=0x%llx prog=0x%llx y=0x%llx a=%u\n",
                  n, put + 1, pOut->submitStatus, pOut->qmdVA, pOut->kernelVA, pOut->outVA,
                  (NvU32)ECLIPSE_SAXPY_A);
        if (status != NV_OK) goto report;
    }

    /* 6. Poll fence + RELEASE0, then verify y[i] == a*i + (100+i) = 4i+100. */
    {
        volatile NvU32 *pSem = (volatile NvU32 *)(pBufCpu + ECLIPSE_SAXPY_SEM_OFF);
        volatile NvU32 *pFence = (volatile NvU32 *)(pBufCpu + ECLIPSE_SAXPY_FENCE_OFF);
        volatile NvU32 *pY = (volatile NvU32 *)(pBufCpu + ECLIPSE_SAXPY_Y_OFF);
        NvU32 i;
        for (i = 0; i < ECLIPSE_LAUNCH_POLL_MS2; i++)
        {
            if (pOut->fenceStatus != NV_OK && *pFence == ECLIPSE_SAXPY_FENCE_PAYLOAD)
            {
                pOut->fenceStatus = NV_OK;
                pOut->fenceIters = i;
            }
            if (pOut->semStatus != NV_OK && *pSem == ECLIPSE_SAXPY_SEM_PAYLOAD)
            {
                pOut->semStatus = NV_OK;
                pOut->semIters = i;
            }
            if (pOut->fenceStatus == NV_OK && pOut->semStatus == NV_OK)
                break;
            os_delay_us(1000);
        }
        if (pOut->fenceStatus != NV_OK) { pOut->fenceStatus = NV_ERR_TIMEOUT; pOut->fenceIters = i; }
        if (pOut->semStatus != NV_OK)   { pOut->semStatus = NV_ERR_TIMEOUT;   pOut->semIters = i; }

        pOut->matchCount = 0;
        for (i = 0; i < 32; i++)
        {
            /* full-correct signature: y[i] = 3*(0x1000+i) + (100+i). */
            if (pY[i] == 0x3000u + 100u + 4u * i)
                pOut->matchCount++;
            else if (pOut->firstBadIdx == 0xFFFFFFFF)
            {
                pOut->firstBadIdx = i;
                pOut->firstBadVal = pY[i];
            }
        }
        pOut->verifyStatus = (pOut->matchCount == 32) ? NV_OK : NV_ERR_INVALID_DATA;
        nv_printf(0, "[eclipse-rm-trace] step23: fence 0x%x (@%u ms) sem 0x%x (@%u ms) correct %u/32\n",
                  pOut->fenceStatus, pOut->fenceIters, pOut->semStatus, pOut->semIters,
                  pOut->matchCount);
        nv_printf(0, "[eclipse-rm-trace] step23 REPLAY y[0..3]: 0x%x 0x%x 0x%x 0x%x (0x3064+4i=all-correct, 0=loads-read-zero, 0x1000+i=stale-R8-store, 100+i=0x64+i=store-dead)\n",
                  pY[0], pY[1], pY[2], pY[3]);
        /* Ask the RM why: MMU fault info for this channel. Fill the struct
         * (survives capture truncation -- the formatter always prints it)
         * AND nv_printf the string form. */
        {
            NV906F_CTRL_GET_MMU_FAULT_INFO_PARAMS fp;
            RM_API *pRmApi = rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL);
            NV_STATUS fs;
            portMemSet(&fp, 0, sizeof(fp));
            fs = pRmApi->Control(pRmApi, g_grAllocCache[gpuInstance].hClient, g_grChanCache[gpuInstance].hChannel,
                                 NV906F_CTRL_CMD_GET_MMU_FAULT_INFO, &fp, sizeof(fp));
            fp.faultString[NV906F_CTRL_MMU_FAULT_STRING_LEN - 1] = '\0';
            pOut->faultCtrlStatus = fs;
            pOut->faultAddrHi = fp.addrHi;
            pOut->faultAddrLo = fp.addrLo;
            pOut->faultType   = fp.faultType;
            nv_printf(0, "[eclipse-rm-trace] step23 MMU-FAULT ctrl=0x%x addr=0x%x%08x type=0x%x str='%s'\n",
                      fs, fp.addrHi, fp.addrLo, fp.faultType, fp.faultString);
        }
    }

report:
    if (pBufCpu != NULL)
        memmgrMemDescEndTransfer(pMemoryManager, pBufMemDesc, TRANSFER_FLAGS_NONE);
    if (pUserdCpu != NULL)
        memmgrMemDescEndTransfer(pMemoryManager, pUserdMemDesc, userdFlags);
    if (pCacheCpu != NULL)
        memmgrMemDescEndTransfer(pMemoryManager, pCacheMemDesc, TRANSFER_FLAGS_NONE);

    /* Cache the result after the FIRST attempt regardless of outcome.
     * procfs regenerates the /proc content once per read() chunk, so a
     * single `cat` used to re-enter this function 2-4 times: each rerun
     * re-seeded the markers (destroying the previous grid's stored
     * evidence) and re-launched on a possibly-wedged channel -- which is
     * also why the captured trace ("fence @2ms") and the final summary
     * ("fence TIMEOUT") could contradict each other in one output. One
     * launch per boot; reruns return this snapshot. */
    portMemCopy(&g_grSaxpyCache, sizeof(g_grSaxpyCache), pOut, sizeof(*pOut));
    g_grSaxpyDone = NV_TRUE;

    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return NV_OK; /* per-stage statuses carry any failure */
}

/* ===================================================================
 * GIOPS BENCHMARK -- integer-ALU throughput.
 *
 * A big grid (BENCH_CTAS x BENCH_TPC threads) where each thread runs
 * BENCH_IMADS IMAD.U32 ops spread across BENCH_ACCUM INDEPENDENT
 * accumulators (Rk = Rk*R2+R3, k rotating over 8 registers). Consecutive
 * instructions touch different accumulators, so the SM issues them
 * back-to-back (delay 1) instead of stalling on each op's ~6-cycle
 * integer-ALU latency: the 8-deep rotation gives an 8-cycle RAW gap per
 * accumulator, > the 6-cycle latency (validated, and the same 8-gap that
 * silicon proved safe in the SAXPY). 256 threads/CTA = 8 warps/CTA so
 * the four SM schedulers stay fed (latency hidden by occupancy). No
 * memory traffic -> pure ALU throughput. Timed by the GPU PTIMER: two
 * host semaphore releases with RELEASE_TIMESTAMP write {payload, ts_ns}
 * -- t0 before SEND_PCAS, t1 after with RELEASE_WFI (drains the grid).
 * ops = threads * IMADS * 2 (each IMAD = a multiply + an add).
 * =================================================================== */
#define ECLIPSE_BENCH_KERNEL_OFF 0x1800
#define ECLIPSE_BENCH_QMD_OFF    0x3200
#define ECLIPSE_BENCH_T0_OFF     0x4000   /* 16 B ts report (start) */
#define ECLIPSE_BENCH_T1_OFF     0x4040   /* 16 B ts report (end)   */
#define ECLIPSE_BENCH_SEM_OFF    0x4080   /* QMD RELEASE0 (4 B)      */
#define ECLIPSE_BENCH_SEM_PAYLOAD 0x5A55B0D5
#define ECLIPSE_BENCH_T0_PAYLOAD  0x0000B000
#define ECLIPSE_BENCH_T1_PAYLOAD  0x0000B111
#define ECLIPSE_BENCH_IMADS      256      /* per thread, over 8 accumulators */
#define ECLIPSE_BENCH_ACCUM      8        /* independent accumulators R4..R11 */
#define ECLIPSE_BENCH_CTAS       2048
#define ECLIPSE_BENCH_TPC        256      /* threads per CTA = 8 warps */
#define ECLIPSE_BENCH_POLL_MS    5000

typedef struct EclipseGrBench
{
    NvU32 lookupStatus;
    NvU32 mapStatus;
    NvU32 tokenStatus;
    NvU32 submitStatus;
    NvU32 semStatus;
    NvU32 numThreads;
    NvU32 imadsPerThread;
    NvU32 pushDwords;
    NvU32 semIters;
    NvU32 reservedPad;
    NvU64 t0Ns;
    NvU64 t1Ns;
    NvU64 elapsedNs;
    NvU64 totalOps;
    NvU64 kernelVA;
    NvU64 qmdVA;
} EclipseGrBench;

static EclipseGrBench g_grBenchCache;
static NvBool g_grBenchDone = NV_FALSE;

NV_STATUS eclipse_rm_bench(NvU32 gpuInstance, EclipseGrBench *pOut)
{
    OBJGPU *pGpu;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    KernelChannel *pKernelChannel = NULL;
    KernelFifo *pKernelFifo;
    MemoryManager *pMemoryManager;
    Memory *pBufMemory = NULL;
    MEMORY_DESCRIPTOR *pBufMemDesc = NULL;
    MEMORY_DESCRIPTOR *pUserdMemDesc = NULL;
    NvU8 *pBufCpu = NULL;
    NvU8 *pUserdCpu = NULL;
    NvU32 userdFlags = TRANSFER_FLAGS_USE_BAR1 |
                       TRANSFER_FLAGS_SHADOW_ALLOC |
                       TRANSFER_FLAGS_SHADOW_INIT_MEM;

    if (pOut == NULL)
        return NV_ERR_INVALID_ARGUMENT;
    if (eclipseDemoForeignGpu(gpuInstance, "bench"))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    if (g_grBenchDone)
    {
        portMemCopy(pOut, sizeof(*pOut), &g_grBenchCache, sizeof(g_grBenchCache));
        return NV_OK;
    }
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->lookupStatus = 0xFFFFFFFF;
    pOut->mapStatus    = 0xFFFFFFFF;
    pOut->tokenStatus  = 0xFFFFFFFF;
    pOut->submitStatus = 0xFFFFFFFF;
    pOut->semStatus    = 0xFFFFFFFF;
    pOut->numThreads     = ECLIPSE_BENCH_CTAS * ECLIPSE_BENCH_TPC;
    pOut->imadsPerThread = ECLIPSE_BENCH_IMADS;

    if (!g_grChanDone[gpuInstance])
        return NV_ERR_INVALID_STATE; /* run step17 first */

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pKernelFifo = GPU_GET_KERNEL_FIFO(pGpu);
    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);

    /* 1. Locate channel + buffer + USERD. */
    {
        NvU32 subdevInst;
        status = serverGetClientUnderLock(&g_resServ, g_grAllocCache[gpuInstance].hClient, &pRsClient);
        if (status == NV_OK)
            status = CliGetKernelChannel(pRsClient, g_grChanCache[gpuInstance].hChannel, &pKernelChannel);
        if (status == NV_OK)
            status = memGetByHandle(pRsClient, g_grChanCache[gpuInstance].hPhysBuf, &pBufMemory);
        if (status == NV_OK)
        {
            pBufMemDesc = pBufMemory->pMemDesc;
            subdevInst = gpumgrGetSubDeviceInstanceFromGpu(pGpu);
            pUserdMemDesc = pKernelChannel->pUserdSubDeviceMemDesc[subdevInst];
            if (pBufMemDesc == NULL || pUserdMemDesc == NULL)
                status = NV_ERR_INVALID_STATE;
        }
        pOut->lookupStatus = status;
        if (status != NV_OK) goto report;
    }

    /* 2. CPU maps. */
    {
        pBufCpu = memmgrMemDescBeginTransfer(pMemoryManager, pBufMemDesc, TRANSFER_FLAGS_NONE);
        pUserdCpu = memmgrMemDescBeginTransfer(pMemoryManager, pUserdMemDesc, userdFlags);
        pOut->mapStatus = (pBufCpu != NULL && pUserdCpu != NULL) ? NV_OK : NV_ERR_GENERIC;
        if (pOut->mapStatus != NV_OK) goto report;
    }

    pOut->kernelVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_BENCH_KERNEL_OFF;
    pOut->qmdVA    = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_BENCH_QMD_OFF;

    /* 3. Emit the IMAD-throughput kernel + build the QMD. */
    {
        volatile NvU32 *k = (volatile NvU32 *)(pBufCpu + ECLIPSE_BENCH_KERNEL_OFF);
        NvU32 *qmd = (NvU32 *)(pBufCpu + ECLIPSE_BENCH_QMD_OFF);
        NvU64 semVA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_BENCH_SEM_OFF;
        NvU32 ki = 0, j;

        /* setup: S2R R0,tid ; MOV R2,3 ; MOV R3,7 ; MOV R4..R11 = 1..8 */
        k[ki++] = 0x00007919; k[ki++] = 0x00000000; k[ki++] = 0x00002100; k[ki++] = 0x000e0200;
        k[ki++] = 0x00027802; k[ki++] = 0x00000003; k[ki++] = 0x00000f00; k[ki++] = 0x000fc400;
        k[ki++] = 0x00037802; k[ki++] = 0x00000007; k[ki++] = 0x00000f00; k[ki++] = 0x000fc400;
        for (j = 0; j < ECLIPSE_BENCH_ACCUM; j++)
        {
            NvU32 r = 4 + j;
            k[ki++] = 0x00007802 | (r << 16);   /* MOV Rr, imm */
            k[ki++] = j + 1;
            k[ki++] = 0x00000f00;
            k[ki++] = 0x000fc400;
        }
        /* IMAD.U32 Rk,Rk,R2,R3 x N, k rotating over 8 accumulators so
         * consecutive ops are independent -> delay 1 (8-deep RAW gap). */
        for (j = 0; j < ECLIPSE_BENCH_IMADS; j++)
        {
            NvU32 r = 4 + (j % ECLIPSE_BENCH_ACCUM);
            k[ki++] = 0x00007224 | (r << 16) | (r << 24);  /* IMAD Rr,Rr,.. */
            k[ki++] = 0x00000002;   /* Rb=R2 */
            k[ki++] = 0x078e0203;   /* signed rrr, Rc=R3 */
            k[ki++] = 0x000fc200;   /* delay 1, no barriers, no wait */
        }
        k[ki++] = 0x0000794d; k[ki++] = 0x00000000; k[ki++] = 0x03800000; k[ki++] = 0x000fea00; /* EXIT */
        for (j = 0; j < 4; j++) { k[ki++] = 0x00007918; k[ki++] = 0; k[ki++] = 0; k[ki++] = 0x000fc000; }

        *(volatile NvU32 *)(pBufCpu + ECLIPSE_BENCH_SEM_OFF) = 0;
        *(volatile NvU32 *)(pBufCpu + ECLIPSE_BENCH_T0_OFF)  = 0;
        *(volatile NvU32 *)(pBufCpu + ECLIPSE_BENCH_T1_OFF)  = 0;
        *(volatile NvU64 *)(pBufCpu + ECLIPSE_BENCH_T0_OFF + 8) = 0;
        *(volatile NvU64 *)(pBufCpu + ECLIPSE_BENCH_T1_OFF + 8) = 0;

        portMemSet(qmd, 0, 256);
        QMD_SET(qmd, QMDF_QMD_MAJOR_VERSION, 2);
        QMD_SET(qmd, QMDF_QMD_VERSION, 2);
        QMD_SET(qmd, QMDF_API_VISIBLE_CALL_LIMIT, 1);
        QMD_SET(qmd, QMDF_SAMPLER_INDEX, 0);
        QMD_SET(qmd, QMDF_SM_GLOBAL_CACHING_ENABLE, 1);
        QMD_SET(qmd, QMDF_CTA_RASTER_WIDTH, ECLIPSE_BENCH_CTAS);
        QMD_SET(qmd, QMDF_CTA_RASTER_HEIGHT, 1);
        QMD_SET(qmd, QMDF_CTA_RASTER_DEPTH, 1);
        QMD_SET(qmd, QMDF_CTA_THREAD_DIMENSION0, ECLIPSE_BENCH_TPC);
        QMD_SET(qmd, QMDF_CTA_THREAD_DIMENSION1, 1);
        QMD_SET(qmd, QMDF_CTA_THREAD_DIMENSION2, 1);
        QMD_SET(qmd, QMDF_PROGRAM_ADDRESS_LOWER, (NvU32)(pOut->kernelVA & 0xFFFFFFFFu));
        QMD_SET(qmd, QMDF_PROGRAM_ADDRESS_UPPER, (NvU32)(pOut->kernelVA >> 32));
        QMD_SET(qmd, QMDF_REGISTER_COUNT_V, ECLIPSE_LAUNCH_REG_COUNT);
        QMD_SET(qmd, QMDF_MIN_SM_CONFIG_SHMEM, 9);
        QMD_SET(qmd, QMDF_TARGET_SM_CONFIG_SHMEM, 9);
        QMD_SET(qmd, QMDF_MAX_SM_CONFIG_SHMEM, 17);
        QMD_SET(qmd, QMDF_CWD_MEMBAR_TYPE, 1);
        QMD_SET(qmd, QMDF_RELEASE_MEMBAR_TYPE, 1);
        QMD_SET(qmd, QMDF_SEMAPHORE_RELEASE_ENABLE0, 1);
        QMD_SET(qmd, QMDF_RELEASE0_ADDRESS_LOWER, (NvU32)(semVA & 0xFFFFFFFFu));
        QMD_SET(qmd, QMDF_RELEASE0_ADDRESS_UPPER, (NvU32)(semVA >> 32));
        QMD_SET(qmd, QMDF_RELEASE0_STRUCTURE_SIZE, 1);
        QMD_SET(qmd, QMDF_RELEASE0_PAYLOAD, ECLIPSE_BENCH_SEM_PAYLOAD);
        osFlushCpuWriteCombineBuffer();
        nv_printf(0, "[eclipse-rm-trace] bench: kernel %u instr (%u IMAD), grid %u CTAs x %u = %u threads\n",
                  ki / 4, (NvU32)ECLIPSE_BENCH_IMADS, (NvU32)ECLIPSE_BENCH_CTAS,
                  (NvU32)ECLIPSE_BENCH_TPC, pOut->numThreads);
    }

    /* 4. Launch: t0 timestamp -> SEND_PCAS -> t1 timestamp (WFI). */
    {
        volatile NvU32 *pb = (volatile NvU32 *)pBufCpu;
        volatile NvU32 *gp = (volatile NvU32 *)(pBufCpu + ECLIPSE_CHAN_GPFIFO_OFF);
        volatile Nvc46fControl *pUserd = (volatile Nvc46fControl *)pUserdCpu;
        NvU32 n = 0, put, gpEntry0, gpEntry1, workToken = 0, runlistId;
        NvU64 pbVA = g_grChanCache[gpuInstance].bufGpuVA;
        NvU64 t0VA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_BENCH_T0_OFF;
        NvU64 t1VA = g_grChanCache[gpuInstance].bufGpuVA + ECLIPSE_BENCH_T1_OFF;

        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SET_OBJECT, 1);
        pb[n++] = TURING_COMPUTE_A;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SET_SHADER_SHARED_MEMORY_WINDOW_A, 2);
        pb[n++] = 0;
        pb[n++] = 0xFE000000;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SET_SHADER_LOCAL_MEMORY_WINDOW_A, 2);
        pb[n++] = 0;
        pb[n++] = 0xFF000000;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_INVALIDATE_SKED_CACHES, 1);
        pb[n++] = 0;
        /* t0: start timestamp (no WFI) */
        pb[n++] = ECLIPSE_PUSH_HDR(0, NVC46F_SEM_ADDR_LO, 5);
        pb[n++] = NvU64_LO32(t0VA);
        pb[n++] = DRF_NUM(C46F, _SEM_ADDR_HI, _OFFSET, NvU64_HI32(t0VA));
        pb[n++] = ECLIPSE_BENCH_T0_PAYLOAD;
        pb[n++] = 0;
        pb[n++] = DRF_DEF(C46F, _SEM_EXECUTE, _OPERATION, _RELEASE) |
                  DRF_DEF(C46F, _SEM_EXECUTE, _RELEASE_WFI, _DIS) |
                  DRF_DEF(C46F, _SEM_EXECUTE, _PAYLOAD_SIZE, _32BIT) |
                  DRF_DEF(C46F, _SEM_EXECUTE, _RELEASE_TIMESTAMP, _EN);
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SEND_PCAS_A, 1);
        pb[n++] = (NvU32)(pOut->qmdVA >> 8);
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SEND_SIGNALING_PCAS_B, 1);
        pb[n++] = DRF_DEF(C5C0, _SEND_SIGNALING_PCAS_B, _INVALIDATE, _TRUE) |
                  DRF_DEF(C5C0, _SEND_SIGNALING_PCAS_B, _SCHEDULE, _TRUE);
        /* t1: end timestamp WITH WFI -- waits for the grid to drain */
        pb[n++] = ECLIPSE_PUSH_HDR(0, NVC46F_SEM_ADDR_LO, 5);
        pb[n++] = NvU64_LO32(t1VA);
        pb[n++] = DRF_NUM(C46F, _SEM_ADDR_HI, _OFFSET, NvU64_HI32(t1VA));
        pb[n++] = ECLIPSE_BENCH_T1_PAYLOAD;
        pb[n++] = 0;
        pb[n++] = DRF_DEF(C46F, _SEM_EXECUTE, _OPERATION, _RELEASE) |
                  DRF_DEF(C46F, _SEM_EXECUTE, _RELEASE_WFI, _EN) |
                  DRF_DEF(C46F, _SEM_EXECUTE, _PAYLOAD_SIZE, _32BIT) |
                  DRF_DEF(C46F, _SEM_EXECUTE, _RELEASE_TIMESTAMP, _EN);
        pOut->pushDwords = n;

        (void)kfifoGenerateWorkSubmitToken(pGpu, pKernelFifo, pKernelChannel, &workToken, NV_TRUE);
        pOut->tokenStatus = NV_OK;
        runlistId = kchannelGetRunlistId(pKernelChannel);

        put = pUserd->GPPut;
        gpEntry0 = DRF_DEF(906F, _GP_ENTRY0, _NO_CONTEXT_SWITCH, _FALSE) |
                   DRF_NUM(906F, _GP_ENTRY0, _GET, NvU64_LO32(pbVA) >> 2);
        gpEntry1 = DRF_NUM(906F, _GP_ENTRY1, _GET_HI, NvU64_HI32(pbVA)) |
                   DRF_NUM(906F, _GP_ENTRY1, _LENGTH, n) |
                   DRF_DEF(906F, _GP_ENTRY1, _LEVEL, _MAIN);
        gp[(put % ECLIPSE_CHAN_GPFIFO_ENTRIES) * 2 + 0] = gpEntry0;
        gp[(put % ECLIPSE_CHAN_GPFIFO_ENTRIES) * 2 + 1] = gpEntry1;
        osFlushCpuWriteCombineBuffer();
        pUserd->GPPut = put + 1;
        osFlushCpuWriteCombineBuffer();

        status = kbusFlushPcieForBar0Doorbell_HAL(pGpu, GPU_GET_KERNEL_BUS(pGpu));
        if (status == NV_OK)
            status = kfifoUpdateUsermodeDoorbell_HAL(pGpu, pKernelFifo,
                                                     workToken);
        pOut->submitStatus = status;
        nv_printf(0, "[eclipse-rm-trace] bench: launch (%u dw) -> 0x%x qmd=0x%llx prog=0x%llx\n",
                  n, pOut->submitStatus, pOut->qmdVA, pOut->kernelVA);
        if (status != NV_OK) goto report;
    }

    /* 5. Poll the t1 timestamp payload, then read both PTIMER stamps. */
    {
        volatile NvU32 *pT1p = (volatile NvU32 *)(pBufCpu + ECLIPSE_BENCH_T1_OFF);
        NvU32 i;
        for (i = 0; i < ECLIPSE_BENCH_POLL_MS; i++)
        {
            if (*pT1p == ECLIPSE_BENCH_T1_PAYLOAD) { pOut->semStatus = NV_OK; break; }
            os_delay_us(1000);
        }
        pOut->semIters = i;
        if (pOut->semStatus != NV_OK) pOut->semStatus = NV_ERR_TIMEOUT;

        pOut->t0Ns = *(volatile NvU64 *)(pBufCpu + ECLIPSE_BENCH_T0_OFF + 8);
        pOut->t1Ns = *(volatile NvU64 *)(pBufCpu + ECLIPSE_BENCH_T1_OFF + 8);
        pOut->elapsedNs = (pOut->t1Ns > pOut->t0Ns) ? (pOut->t1Ns - pOut->t0Ns) : 0;
        pOut->totalOps = (NvU64)pOut->numThreads * (NvU64)ECLIPSE_BENCH_IMADS * 2ull;
        nv_printf(0, "[eclipse-rm-trace] bench: sem 0x%x (@%u ms) dt=%llu ns ops=%llu\n",
                  pOut->semStatus, pOut->semIters, pOut->elapsedNs, pOut->totalOps);
    }

report:
    if (pBufCpu != NULL)
        memmgrMemDescEndTransfer(pMemoryManager, pBufMemDesc, TRANSFER_FLAGS_NONE);
    if (pUserdCpu != NULL)
        memmgrMemDescEndTransfer(pMemoryManager, pUserdMemDesc, userdFlags);

    portMemCopy(&g_grBenchCache, sizeof(g_grBenchCache), pOut, sizeof(*pOut));
    g_grBenchDone = NV_TRUE;

    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return NV_OK;
}

/*
 * Step-9: the rest of the real RmInitAdapter device bring-up
 * (arch/nvalloc/unix/src/osinit.c, RmInitNvDevice), run after kgspInitRm
 * exactly like the Linux driver does:
 *
 *   gpumgrStatePreInitGpu -> gpumgrStateInitGpu ->
 *   intrSetIntrEn(DISABLED) -> gpumgrStateLoadGpu(GPU_STATE_DEFAULT)
 *
 * This runs every kernel-side engine's StatePreInit/StateInit/StateLoad
 * against the live GSP (FIFO, GMMU, bus/BAR mappings, memory manager, CE,
 * ...) -- the gateway to actually using the GPU. Interrupts are explicitly
 * left DISABLED (same call the real driver makes before StateLoad), which
 * also matches Eclipse's fully-polled operation. Each phase's status is
 * reported separately so a failure names its phase; the RM's own
 * LEVEL_ERROR prints (and our RmMsg-enabled files) land in the /proc
 * capture for the exact failing engine.
 */
#include "gpu/intr/intr.h"

typedef struct EclipseStateInitResult
{
    NvU32 preInitStatus;
    NvU32 initStatus;
    NvU32 loadStatus;
} EclipseStateInitResult;

NV_STATUS eclipse_rm_state_init(NvU32 gpuInstance, EclipseStateInitResult *pOut)
{
    OBJGPU *pGpu;
    Intr *pIntr;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    const NvU32 not_run = 0xFFFFFFFFu;

    if (pOut == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    pOut->preInitStatus = not_run;
    pOut->initStatus    = not_run;
    pOut->loadStatus    = not_run;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);

    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }

    /*
     * Hold ONLY the API lock here -- NOT the GPU locks. This was the silent
     * 0x63: the gpumgrState*Gpu wrappers each open with
     * rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, ...) (gpu_mgr.c) and acquire
     * the GPU locks themselves around gpuStatePreInit/Init/Load (that is who
     * satisfies gpuStatePreInit's rmGpuLockIsOwner assert). With our wrapper
     * pre-holding the group lock, that acquire found the lock already
     * running and returned NV_ERR_STATE_IN_USE (locks.c) without printing
     * anything, before a single engine ran. RmInitNvDevice (osinit.c) calls
     * these wrappers with only the API lock held -- match it exactly.
     */
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    /*
     * Version stamp: the previous debugging round burned a reboot because the
     * on-disk kernel was stale (output byte-identical to the prior build, new
     * narration absent) and there was no way to tell from the photo. Bump
     * this string whenever step-9 diagnostics change so the output
     * self-identifies which build produced it.
     */
    ECLIPSE_TRACE("state_init: narration v5 (osMapGPU implemented -- doorbell-region NULL+0x90 fix; expect StateLoad to complete)");
    ECLIPSE_TRACE("state_init: before gpumgrStatePreInitGpu");
    pOut->preInitStatus = gpumgrStatePreInitGpu(pGpu);
    nv_printf(0, "[eclipse-rm-trace] state_init: gpumgrStatePreInitGpu -> 0x%x\n",
              pOut->preInitStatus);
    if (pOut->preInitStatus != NV_OK)
    {
        goto unlock;
    }

    ECLIPSE_TRACE("state_init: before gpumgrStateInitGpu");
    pOut->initStatus = gpumgrStateInitGpu(pGpu);
    nv_printf(0, "[eclipse-rm-trace] state_init: gpumgrStateInitGpu -> 0x%x\n",
              pOut->initStatus);
    if (pOut->initStatus != NV_OK)
    {
        goto unlock;
    }

    /* Same as RmInitNvDevice: keep RM's interrupt enable state at zero so
     * nothing gets enabled during StateLoad (Eclipse is fully polled). */
    pIntr = GPU_GET_INTR(pGpu);
    if (pIntr != NULL)
    {
        intrSetIntrEn(pIntr, INTERRUPT_TYPE_DISABLED);
    }

    ECLIPSE_TRACE("state_init: before gpumgrStateLoadGpu");
    pOut->loadStatus = gpumgrStateLoadGpu(pGpu, GPU_STATE_DEFAULT);
    nv_printf(0, "[eclipse-rm-trace] state_init: gpumgrStateLoadGpu -> 0x%x\n",
              pOut->loadStatus);

unlock:
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return NV_OK;
}

/*
 * Step-10: first real DATA MOVEMENT through the copy engine on the
 * state-loaded GPU. Uses the RM's own internal CE utility channel
 * (MemoryManager.pCeUtils -- constructed during gpuStateLoad's
 * post-scheduling-enable callbacks, mem_mgr.c memmgrInitCeUtils), i.e. the
 * exact same machinery the RM's VRAM scrubber uses, on the exact doorbell
 * path (channelFillGpFifo -> pDoorbellRegisterOffset) that step 9 debugging
 * fixed via the real osMapGPU:
 *
 *   1. Allocate two vidmem buffers A and B (memdescCreate + memdescTagAlloc,
 *      the same pattern kbusVerifyBar2 uses -- already proven on this
 *      hardware during gpuStateInit).
 *   2. CE-memset B with a poison pattern, CE-memset A with the test pattern
 *      (both synchronous: ceutilsMemset waits on the channel semaphore via
 *      channelWaitForFinishPayload -- CE completion is itself part of the
 *      proof).
 *   3. CE-memcopy A -> B.
 *   4. Map B for CPU access through BAR2 (kbusMapRmAperture_HAL, the mapping
 *      path gpuStateInit's MMU self-test already validated) and verify every
 *      dword equals the test pattern -- proving the bytes physically moved
 *      through the GPU's copy engine into VRAM.
 *
 * Every phase reports its own NV_STATUS so a partial failure is directly
 * attributable. All buffers are freed on every path.
 */
typedef struct EclipseStep10Result
{
    NvU32 ceUtilsStatus;   /* pCeUtils present? */
    NvU32 allocAStatus;
    NvU32 allocBStatus;
    NvU32 poisonStatus;    /* CE memset B = poison */
    NvU32 memsetStatus;    /* CE memset A = pattern */
    NvU32 copyStatus;      /* CE copy A -> B */
    NvU32 verifyStatus;    /* CPU readback of B */
    NvU64 bufferSize;
    NvU64 paA;
    NvU64 paB;
    NvU32 pattern;
    NvU32 poison;
    NvU32 dwordsChecked;
    NvU32 mismatchCount;
    NvU32 firstMismatchIdx;
    NvU32 firstMismatchVal;
} EclipseStep10Result;

NV_STATUS eclipse_rm_step10(NvU32 gpuInstance, EclipseStep10Result *pOut)
{
    OBJGPU *pGpu;
    MemoryManager *pMemoryManager;
    MEMORY_DESCRIPTOR *pMemDescA = NULL;
    MEMORY_DESCRIPTOR *pMemDescB = NULL;
    NvU8 *pVaA = NULL;
    NvU8 *pVaB = NULL;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    GPU_MASK gpusLockedMask = 0;
    const NvU64 SIZE = 256 * 1024;      /* 256 KiB: big enough to be a real
                                         * transfer, small enough that the
                                         * uncached BAR2 readback stays fast */
    const NvU32 PATTERN = 0xCAFED00Du;
    const NvU32 POISON  = 0x0BAD0BADu;
    /*
     * CE memset REAL semantics (learned on hardware, v1 of this test): the
     * pushbuffer builder programs SET_REMAP_COMPONENTS with
     * _COMPONENT_SIZE_ONE / _NUM_DST_COMPONENTS_ONE (channel_utils.c:1009),
     * so only the LOW BYTE of `pattern` is written, replicated across the
     * surface -- memset A=0xcafed00d really fills A with 0x0d bytes, and the
     * v1 run read back a perfectly uniform 0x0d0d0d0d (proof the memset,
     * copy AND readback all worked; only the test's expectation was wrong).
     */
#define ECLIPSE_BYTE_REP(x) (((NvU32)((x) & 0xFFu)) * 0x01010101u)
    /* Per-dword unique expected value for the CPU-filled copy test: catches
     * offset/aliasing errors a repeated byte cannot. 0x01000193 = FNV prime. */
#define ECLIPSE_FILL(i) (PATTERN ^ ((NvU32)(i) * 0x01000193u))
    const NvU32 not_run = 0xFFFFFFFFu;

    if (pOut == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->ceUtilsStatus = not_run;
    pOut->allocAStatus  = not_run;
    pOut->allocBStatus  = not_run;
    pOut->poisonStatus  = not_run;
    pOut->memsetStatus  = not_run;
    pOut->copyStatus    = not_run;
    pOut->verifyStatus  = not_run;
    pOut->bufferSize    = SIZE;
    pOut->pattern       = PATTERN;
    pOut->poison        = POISON;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);

    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized || !pGpu->bStateLoaded)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }

    /* Same lock discipline as step 8: API lock + this GPU's group lock (CE
     * submission RPCs and vidmem allocation both assert GPU-lock ownership). */
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuGroupLockAcquire(pGpu->gpuInstance, GPU_LOCK_GRP_SUBDEVICE,
                                   GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT,
                                   &gpusLockedMask);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    ECLIPSE_TRACE("step10: CE data-movement test v2 (byte-remap-aware memset verify + CPU-unique-fill copy verify)");

    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);
    if (pMemoryManager == NULL || pMemoryManager->pCeUtils == NULL)
    {
        pOut->ceUtilsStatus = NV_ERR_OBJECT_NOT_FOUND;
        ECLIPSE_TRACE("step10: pCeUtils missing (gpuStateLoad incomplete?)");
        goto unlock;
    }
    pOut->ceUtilsStatus = NV_OK;

    /* --- vidmem buffers A and B, kbusVerifyBar2's own allocation pattern --- */
    pOut->allocAStatus = memdescCreate(&pMemDescA, pGpu, SIZE, 0, NV_TRUE,
                                       ADDR_FBMEM, NV_MEMORY_UNCACHED,
                                       MEMDESC_FLAGS_NONE);
    if (pOut->allocAStatus == NV_OK)
    {
        memdescTagAlloc(pOut->allocAStatus,
                        NV_FB_ALLOC_RM_INTERNAL_OWNER_UNNAMED_TAG_65, pMemDescA);
    }
    nv_printf(0, "[eclipse-rm-trace] step10: alloc A -> 0x%x\n", pOut->allocAStatus);
    if (pOut->allocAStatus != NV_OK)
    {
        goto cleanup;
    }
    pOut->paA = memdescGetPhysAddr(pMemDescA, AT_GPU, 0);

    pOut->allocBStatus = memdescCreate(&pMemDescB, pGpu, SIZE, 0, NV_TRUE,
                                       ADDR_FBMEM, NV_MEMORY_UNCACHED,
                                       MEMDESC_FLAGS_NONE);
    if (pOut->allocBStatus == NV_OK)
    {
        memdescTagAlloc(pOut->allocBStatus,
                        NV_FB_ALLOC_RM_INTERNAL_OWNER_UNNAMED_TAG_65, pMemDescB);
    }
    nv_printf(0, "[eclipse-rm-trace] step10: alloc B -> 0x%x\n", pOut->allocBStatus);
    if (pOut->allocBStatus != NV_OK)
    {
        goto cleanup;
    }
    pOut->paB = memdescGetPhysAddr(pMemDescB, AT_GPU, 0);
    nv_printf(0, "[eclipse-rm-trace] step10: A PA=0x%llx B PA=0x%llx size=0x%llx\n",
              pOut->paA, pOut->paB, SIZE);

    /* --- CPU (BAR2) mappings of both buffers, up front: the memset spot
     * checks and the CPU fill/verify all need them, and BAR2 mapping was
     * already proven by gpuStateInit's own MMU self-test --- */
    pVaA = kbusMapRmAperture_HAL(pGpu, pMemDescA);
    pVaB = kbusMapRmAperture_HAL(pGpu, pMemDescB);
    if (pVaA == NULL || pVaB == NULL)
    {
        pOut->verifyStatus = NV_ERR_INSUFFICIENT_RESOURCES;
        ECLIPSE_TRACE("step10: BAR2 map of A/B failed");
        goto cleanup;
    }

    /* --- CE memset B = poison, spot-verified (byte-remap semantics) --- */
    {
        CEUTILS_MEMSET_PARAMS params;
        portMemSet(&params, 0, sizeof(params));
        params.pMemDesc = pMemDescB;
        params.offset   = 0;
        params.length   = SIZE;
        params.pattern  = POISON;
        params.flags    = 0; /* synchronous */
        pOut->poisonStatus = ceutilsMemset(pMemoryManager->pCeUtils, &params);
        if (pOut->poisonStatus == NV_OK)
        {
            NvU32 first = MEM_RD32(pVaB);
            NvU32 last  = MEM_RD32(pVaB + SIZE - 4);
            if (first != ECLIPSE_BYTE_REP(POISON) || last != ECLIPSE_BYTE_REP(POISON))
            {
                nv_printf(0, "[eclipse-rm-trace] step10: poison spot-check first=0x%x last=0x%x expected=0x%x\n",
                          first, last, ECLIPSE_BYTE_REP(POISON));
                pOut->poisonStatus = NV_ERR_INVALID_DATA;
            }
        }
    }
    nv_printf(0, "[eclipse-rm-trace] step10: CE memset B=poison + spot-check -> 0x%x\n",
              pOut->poisonStatus);
    if (pOut->poisonStatus != NV_OK)
    {
        goto cleanup;
    }

    /* --- CE memset A = pattern low byte, spot-verified the same way --- */
    {
        CEUTILS_MEMSET_PARAMS params;
        portMemSet(&params, 0, sizeof(params));
        params.pMemDesc = pMemDescA;
        params.offset   = 0;
        params.length   = SIZE;
        params.pattern  = PATTERN;
        params.flags    = 0;
        pOut->memsetStatus = ceutilsMemset(pMemoryManager->pCeUtils, &params);
        if (pOut->memsetStatus == NV_OK)
        {
            NvU32 first = MEM_RD32(pVaA);
            NvU32 last  = MEM_RD32(pVaA + SIZE - 4);
            if (first != ECLIPSE_BYTE_REP(PATTERN) || last != ECLIPSE_BYTE_REP(PATTERN))
            {
                nv_printf(0, "[eclipse-rm-trace] step10: memset spot-check first=0x%x last=0x%x expected=0x%x\n",
                          first, last, ECLIPSE_BYTE_REP(PATTERN));
                pOut->memsetStatus = NV_ERR_INVALID_DATA;
            }
        }
    }
    nv_printf(0, "[eclipse-rm-trace] step10: CE memset A=pattern + spot-check -> 0x%x\n",
              pOut->memsetStatus);
    if (pOut->memsetStatus != NV_OK)
    {
        goto cleanup;
    }

    /* --- CPU-fill A with a per-dword unique sequence, then CE copy A -> B.
     * A repeated byte can't catch offset or aliasing bugs; a unique value in
     * every dword proves the copy engine moved THESE 256 KiB, in order. --- */
    {
        CEUTILS_MEMCOPY_PARAMS params;
        NvU32 i;
        const NvU32 n = (NvU32)(SIZE / 4);
        for (i = 0; i < n; i++)
        {
            MEM_WR32(pVaA + i * 4, ECLIPSE_FILL(i));
        }
        osFlushCpuWriteCombineBuffer();

        portMemSet(&params, 0, sizeof(params));
        params.pSrcMemDesc = pMemDescA;
        params.pDstMemDesc = pMemDescB;
        params.srcOffset   = 0;
        params.dstOffset   = 0;
        params.length      = SIZE;
        params.flags       = 0;
        pOut->copyStatus = ceutilsMemcopy(pMemoryManager->pCeUtils, &params);
    }
    nv_printf(0, "[eclipse-rm-trace] step10: CPU fill A + CE copy A->B -> 0x%x\n",
              pOut->copyStatus);
    if (pOut->copyStatus != NV_OK)
    {
        goto cleanup;
    }

    /* --- CPU readback of B through BAR2: every dword must equal the unique
     * fill value the CPU wrote into A --- */
    {
        NvU32 i;
        const NvU32 n = (NvU32)(SIZE / 4);
        pOut->dwordsChecked = n;
        for (i = 0; i < n; i++)
        {
            NvU32 v = MEM_RD32(pVaB + i * 4);
            if (v != ECLIPSE_FILL(i))
            {
                if (pOut->mismatchCount == 0)
                {
                    pOut->firstMismatchIdx = i;
                    pOut->firstMismatchVal = v;
                }
                pOut->mismatchCount++;
            }
        }
        pOut->verifyStatus = (pOut->mismatchCount == 0) ? NV_OK
                                                        : NV_ERR_INVALID_DATA;
    }
    nv_printf(0, "[eclipse-rm-trace] step10: verify -> 0x%x (%u dwords, %u mismatches)\n",
              pOut->verifyStatus, pOut->dwordsChecked, pOut->mismatchCount);

cleanup:
    if (pVaA != NULL)
    {
        kbusUnmapRmAperture_HAL(pGpu, pMemDescA, &pVaA, NV_TRUE);
    }
    if (pVaB != NULL)
    {
        kbusUnmapRmAperture_HAL(pGpu, pMemDescB, &pVaB, NV_TRUE);
    }
    if (pMemDescB != NULL)
    {
        memdescFree(pMemDescB);
        memdescDestroy(pMemDescB);
    }
    if (pMemDescA != NULL)
    {
        memdescFree(pMemDescA);
        memdescDestroy(pMemDescA);
    }

unlock:
    rmGpuGroupLockRelease(gpusLockedMask, GPUS_LOCK_FLAGS_NONE);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return NV_OK;
}

/*
 * eclipse_rm_ce_blit -- CE-copy from a pre-existing host-sysmem physical
 * range (the compositor's dumb buffer) into a pre-existing VRAM range (the
 * UEFI GOP scanout framebuffer) via the persistent CeUtils channel.
 *
 * BAR1 <-> VRAM-offset relationship on TU10x:
 *   BAR1 is a linear aperture onto VRAM starting at offset 0 with no
 *   block remapping in the default RM configuration -- NV_PBUS_BAR1_BLOCK
 *   holds the aperture base register, but kbusPreInitBus_GH100 / Turing
 *   leave it at 0 so the window is linear from VRAM byte 0.  The UEFI GOP
 *   framebuffer is mapped by firmware at bar1_phys (or bar1_phys + small
 *   alignment offset), so its VRAM physical offset is simply:
 *     dstFbVramOffset = boot_fb_phys_cpu - bar1_phys
 *   Pass that value as dstFbVramOffset.  memdescDescribe(ADDR_FBMEM, off)
 *   targets the real scanout surface directly without any BAR mapping.
 *
 * DST: ADDR_FBMEM described at dstFbVramOffset -- the scanout surface.
 * SRC: ADDR_SYSMEM described at srcSysmemPa   -- the compositor dumb
 *      buffer.  CeUtils resolves SYSMEM via the GMMU SYSMEM aperture
 *      (PCIe peer-DMA), no explicit BAR1/BAR2 mapping required.
 *
 * The copy is submitted ASYNC. Completion is polled with a 100ms deadline
 * by eclipse_rm_ce_poll (see ce_finish in rm_init.rs) AFTER this function
 * has dropped the RM API and GPU locks -- holding those locks across the
 * poll starved TLB shootdowns and froze the desktop.  No additional fence
 * is needed for scanout visibility: PCIe write-combine ordering guarantees
 * the display engine sees the updated bytes on its next line-fetch after
 * the semaphore. Memdescs stay alive in g_eclipseCeInflight until
 * eclipse_rm_ce_release_inflight.
 *
 * Callers must ensure CPU writes to srcSysmemPa are visible before calling
 * (osFlushCpuWriteCombineBuffer if the dumb-buffer mapping is WC) -- this
 * function calls it internally as a belt-and-suspenders measure.
 */
/*
 * eclipse_ce_wait_bounded -- poll a submitted (ASYNC) CE copy to completion
 * with a hard deadline, servicing interrupts between polls.
 *
 * The synchronous ceutilsMemcopy path (flags=0) waits INSIDE the RM with the
 * API and GPU locks held; when a copy never completes (first observed with
 * the per-frame P2P present into the un-driven console GPU's BAR1), that
 * wait never returns, the waiting CPU stops servicing TLB-shootdown IPIs,
 * and the machine dies in the 8s spinlock-deadlock detector (HOLDER stuck
 * waiting for a TLB ack from the CPU spinning here).  Submitting ASYNC and
 * polling ceutilsUpdateProgress ourselves bounds the damage: 100ms deadline
 * (a healthy full-frame copy is well under 1 ms of DMA), NV_ERR_TIMEOUT on
 * expiry.  Never flags=0 sync wait.  The Rust caller latches CE-present off
 * for the boot on any failure, so a wedged channel is abandoned rather than
 * re-poked every frame.
 *
 * osDelay(1) is 1 ms granularity -- a healthy copy would pay a full millisecond
 * on the first poll.  Busy-poll with osSpinLoop (interrupt-friendly, pumps
 * TLB shootdowns) for the first ~500 µs, then osDelay for the remaining
 * budget up to 100 ms.
 *
 * MUST be called without the RM API lock or GPU lock. ceutilsUpdateProgress
 * only reads the channel completion semaphore in sysmem; the locks are not
 * required and holding them here is what made present freeze the machine.
 */
static NV_STATUS eclipse_ce_wait_bounded(MemoryManager *pMemoryManager, NvU64 submittedWorkId)
{
    NvU64 startUs = osGetTimestamp(); /* microseconds, freq = 1e6 */
    NvU32 spins = 0;
    NvBool pastBusy = NV_FALSE;

    while (ceutilsUpdateProgress(pMemoryManager->pCeUtils) < submittedWorkId)
    {
        NvU64 nowUs = osGetTimestamp();

        if (startUs != 0 && nowUs >= startUs + 100000ULL)
            return NV_ERR_TIMEOUT;

        if (!pastBusy)
        {
            NvBool stillBusy;
            if (startUs == 0)
                stillBusy = (spins < 64U);
            else
                stillBusy = ((nowUs - startUs) < 500ULL);

            if (stillBusy)
            {
                osSpinLoop();
                spins++;
                continue;
            }
            pastBusy = NV_TRUE;
        }

        /* 50 µs ticks: a copy that finished at ~600 µs must not wait until 1.5 ms. */
        osSpinLoop();
        osDelayUs(50);
        if (startUs == 0 && ++spins >= 2000U)
            return NV_ERR_TIMEOUT;
    }
    return NV_OK;
}

/*
 * One in-flight CE blit. Present is a single thread, so one slot is enough.
 * Memdescs are described (they do not own pages) and must stay live until
 * the CE finishes DMA -- they are freed by eclipse_rm_ce_release_inflight
 * after the wait, not by the submit path.
 */
typedef struct
{
    NvBool             busy;
    NvU32              gpuInstance;
    MEMORY_DESCRIPTOR *pSrc;
    MEMORY_DESCRIPTOR *pDst;
} ECLIPSE_CE_INFLIGHT;

static ECLIPSE_CE_INFLIGHT g_eclipseCeInflight;

static void eclipse_ce_inflight_free_locked(void)
{
    if (g_eclipseCeInflight.pDst != NULL)
    {
        memdescFree(g_eclipseCeInflight.pDst);
        memdescDestroy(g_eclipseCeInflight.pDst);
        g_eclipseCeInflight.pDst = NULL;
    }
    if (g_eclipseCeInflight.pSrc != NULL)
    {
        memdescFree(g_eclipseCeInflight.pSrc);
        memdescDestroy(g_eclipseCeInflight.pSrc);
        g_eclipseCeInflight.pSrc = NULL;
    }
    g_eclipseCeInflight.busy = NV_FALSE;
}

static void eclipse_ce_stash_locked(
    NvU32 gpuInstance,
    MEMORY_DESCRIPTOR *pSrc,
    MEMORY_DESCRIPTOR *pDst)
{
    if (g_eclipseCeInflight.busy)
        eclipse_ce_inflight_free_locked();
    g_eclipseCeInflight.gpuInstance = gpuInstance;
    g_eclipseCeInflight.pSrc = pSrc;
    g_eclipseCeInflight.pDst = pDst;
    g_eclipseCeInflight.busy = NV_TRUE;
}

NV_STATUS eclipse_rm_ce_blit(
    NvU32 gpuInstance,
    NvU64 dstFbVramOffset,
    NvU64 srcSysmemPa,
    NvU64 size,
    NvU64 *pWorkId)
{
    OBJGPU            *pGpu;
    MemoryManager     *pMemoryManager;
    MEMORY_DESCRIPTOR *pSrcMemDesc     = NULL;
    MEMORY_DESCRIPTOR *pDstMemDesc     = NULL;
    CEUTILS_MEMCOPY_PARAMS params;
    NV_STATUS          status;
    THREAD_STATE_NODE  threadState;
    GPU_MASK           gpusLockedMask  = 0;

    if (size == 0 || pWorkId == NULL)
        return NV_ERR_INVALID_ARGUMENT;
    *pWorkId = 0;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);

    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized || !pGpu->bStateLoaded)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }

    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuGroupLockAcquire(pGpu->gpuInstance, GPU_LOCK_GRP_SUBDEVICE,
                                   GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT,
                                   &gpusLockedMask);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);
    if (pMemoryManager == NULL || pMemoryManager->pCeUtils == NULL)
    {
        nv_printf(0, "[eclipse-rm-trace] ce_blit: pCeUtils missing (gpuStateLoad incomplete?)\n");
        status = NV_ERR_OBJECT_NOT_FOUND;
        goto unlock;
    }

    /* DST: the GOP scanout surface -- FBMEM at the given VRAM offset.
     * memdescDescribe fills the contiguous physical address directly so no
     * RM heap allocation touches the live scanout region. */
    status = memdescCreate(&pDstMemDesc, pGpu, size, 0, NV_TRUE,
                           ADDR_FBMEM, NV_MEMORY_UNCACHED, MEMDESC_FLAGS_NONE);
    if (status != NV_OK)
    {
        nv_printf(0, "[eclipse-rm-trace] ce_blit: DST memdescCreate -> 0x%x\n", status);
        goto cleanup;
    }
    memdescDescribe(pDstMemDesc, ADDR_FBMEM, dstFbVramOffset, size);

    /* SRC: the compositor's dumb buffer -- contiguous SYSMEM at srcSysmemPa.
     * The CE accesses SYSMEM via the GMMU SYSMEM aperture (PCIe peer-DMA);
     * no explicit BAR mapping is required on the GPU side. */
    status = memdescCreate(&pSrcMemDesc, pGpu, size, 0, NV_TRUE,
                           ADDR_SYSMEM, NV_MEMORY_CACHED, MEMDESC_FLAGS_NONE);
    if (status != NV_OK)
    {
        nv_printf(0, "[eclipse-rm-trace] ce_blit: SRC memdescCreate -> 0x%x\n", status);
        goto cleanup;
    }
    memdescDescribe(pSrcMemDesc, ADDR_SYSMEM, srcSysmemPa, size);

    /* Flush CPU WC writes so the CE sees current pixel data. */
    osFlushCpuWriteCombineBuffer();

    portMemSet(&params, 0, sizeof(params));
    params.pSrcMemDesc = pSrcMemDesc;
    params.pDstMemDesc = pDstMemDesc;
    params.srcOffset   = 0;
    params.dstOffset   = 0;
    params.length      = size;
    params.flags       = NV0050_CTRL_MEMCOPY_FLAGS_ASYNC; /* wait outside locks */
    status = ceutilsMemcopy(pMemoryManager->pCeUtils, &params);
    if (status == NV_OK)
    {
        *pWorkId = params.submittedWorkId;
        eclipse_ce_stash_locked(gpuInstance, pSrcMemDesc, pDstMemDesc);
        pSrcMemDesc = NULL;
        pDstMemDesc = NULL;
    }
    {
        static NvU32 s_n = 0;
        NvU32 n = ++s_n;
        if (status != NV_OK || n <= 2 || (n % 64U) == 0)
            nv_printf(0, "[eclipse-rm-trace] ce_blit: ceutilsMemcopy(src_pa=0x%llx dst_vram=0x%llx size=0x%llx) -> 0x%x workId=%llu\n",
                      srcSysmemPa, dstFbVramOffset, size, status, (unsigned long long)*pWorkId);
    }

cleanup:
    if (pDstMemDesc != NULL)
    {
        memdescFree(pDstMemDesc);
        memdescDestroy(pDstMemDesc);
    }
    if (pSrcMemDesc != NULL)
    {
        memdescFree(pSrcMemDesc);
        memdescDestroy(pSrcMemDesc);
    }

unlock:
    rmGpuGroupLockRelease(gpusLockedMask, GPUS_LOCK_FLAGS_NONE);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * eclipse_rm_ce_fill_fb -- CE-memset the GOP scanout framebuffer to a solid
 * colour via the persistent CeUtils channel.
 *
 * Use as a visual self-test to confirm dstFbVramOffset is correct before
 * wiring the full sysmem->VRAM copy: a correct offset produces a solid-
 * colour screen; a wrong offset leaves the display unchanged (or corrupts
 * off-screen VRAM, harmlessly).
 *
 * Note on pattern semantics: the CE SET_REMAP_COMPONENTS pushbuffer method
 * uses _COMPONENT_SIZE_ONE / _NUM_DST_COMPONENTS_ONE -- only the LOW BYTE
 * of pattern is written, replicated across the surface.  Pass 0x00 for
 * black, 0xFF for white, 0x00 for off.  This matches step10's behaviour.
 */
NV_STATUS eclipse_rm_ce_fill_fb(
    NvU32 gpuInstance,
    NvU64 fbVramOffset,
    NvU64 size,
    NvU32 pattern)
{
    OBJGPU            *pGpu;
    MemoryManager     *pMemoryManager;
    MEMORY_DESCRIPTOR *pMemDesc       = NULL;
    CEUTILS_MEMSET_PARAMS params;
    NV_STATUS          status;
    THREAD_STATE_NODE  threadState;
    GPU_MASK           gpusLockedMask = 0;

    if (size == 0)
        return NV_ERR_INVALID_ARGUMENT;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);

    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized || !pGpu->bStateLoaded)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }

    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuGroupLockAcquire(pGpu->gpuInstance, GPU_LOCK_GRP_SUBDEVICE,
                                   GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT,
                                   &gpusLockedMask);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);
    if (pMemoryManager == NULL || pMemoryManager->pCeUtils == NULL)
    {
        nv_printf(0, "[eclipse-rm-trace] ce_fill_fb: pCeUtils missing (gpuStateLoad incomplete?)\n");
        status = NV_ERR_OBJECT_NOT_FOUND;
        goto unlock;
    }

    /* FBMEM at the given VRAM offset, described directly (no RM heap alloc). */
    status = memdescCreate(&pMemDesc, pGpu, size, 0, NV_TRUE,
                           ADDR_FBMEM, NV_MEMORY_UNCACHED, MEMDESC_FLAGS_NONE);
    if (status != NV_OK)
    {
        nv_printf(0, "[eclipse-rm-trace] ce_fill_fb: memdescCreate -> 0x%x\n", status);
        goto cleanup;
    }
    memdescDescribe(pMemDesc, ADDR_FBMEM, fbVramOffset, size);

    portMemSet(&params, 0, sizeof(params));
    params.pMemDesc = pMemDesc;
    params.offset   = 0;
    params.length   = size;
    params.pattern  = pattern;
    params.flags    = 0; /* synchronous */
    status = ceutilsMemset(pMemoryManager->pCeUtils, &params);
    nv_printf(0, "[eclipse-rm-trace] ce_fill_fb: ceutilsMemset(off=0x%llx size=0x%llx pat=0x%x) -> 0x%x\n",
              fbVramOffset, size, pattern, status);

cleanup:
    if (pMemDesc != NULL)
    {
        memdescFree(pMemDesc);
        memdescDestroy(pMemDesc);
    }

unlock:
    rmGpuGroupLockRelease(gpusLockedMask, GPUS_LOCK_FLAGS_NONE);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * eclipse_rm_ce_fill_fb_p2p -- like eclipse_rm_ce_fill_fb, but the destination
 * is a raw HOST physical address (`dstHostPa`) described as ADDR_SYSMEM instead
 * of this GPU's own VRAM. Run on the COMPUTE GPU (which boots reliably) with
 * dstHostPa = the CONSOLE GPU's scanout-FB BAR1 physical address: the compute
 * GPU's CE then issues PCIe writes to that address, which the fabric routes
 * peer-to-peer into the console GPU's BAR1 -> its VRAM. This sidesteps the
 * console GPU's flaky SEC2-resume bring-up entirely. If PCIe P2P is blocked by
 * the chipset (ACS), the CE still completes but the writes never land (screen
 * unchanged) -- the empirical test.
 */
NV_STATUS eclipse_rm_ce_fill_fb_p2p(
    NvU32 gpuInstance,
    NvU64 dstHostPa,
    NvU64 size,
    NvU32 pattern)
{
    OBJGPU            *pGpu;
    MemoryManager     *pMemoryManager;
    MEMORY_DESCRIPTOR *pMemDesc       = NULL;
    CEUTILS_MEMSET_PARAMS params;
    NV_STATUS          status;
    THREAD_STATE_NODE  threadState;
    GPU_MASK           gpusLockedMask = 0;

    if (size == 0)
        return NV_ERR_INVALID_ARGUMENT;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);

    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized || !pGpu->bStateLoaded)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }

    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuGroupLockAcquire(pGpu->gpuInstance, GPU_LOCK_GRP_SUBDEVICE,
                                   GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT,
                                   &gpusLockedMask);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);
    if (pMemoryManager == NULL || pMemoryManager->pCeUtils == NULL)
    {
        nv_printf(0, "[eclipse-rm-trace] ce_fill_fb_p2p: pCeUtils missing (gpuStateLoad incomplete?)\n");
        status = NV_ERR_OBJECT_NOT_FOUND;
        goto unlock;
    }

    /* Destination: a raw host physical address (a peer GPU's BAR1) described as
     * ADDR_SYSMEM, UNCACHED (it is device MMIO, not cacheable RAM). */
    status = memdescCreate(&pMemDesc, pGpu, size, 0, NV_TRUE,
                           ADDR_SYSMEM, NV_MEMORY_UNCACHED, MEMDESC_FLAGS_NONE);
    if (status != NV_OK)
    {
        nv_printf(0, "[eclipse-rm-trace] ce_fill_fb_p2p: memdescCreate -> 0x%x\n", status);
        goto cleanup;
    }
    memdescDescribe(pMemDesc, ADDR_SYSMEM, dstHostPa, size);

    portMemSet(&params, 0, sizeof(params));
    params.pMemDesc = pMemDesc;
    params.offset   = 0;
    params.length   = size;
    params.pattern  = pattern;
    params.flags    = 0; /* synchronous */
    status = ceutilsMemset(pMemoryManager->pCeUtils, &params);
    nv_printf(0, "[eclipse-rm-trace] ce_fill_fb_p2p: ceutilsMemset(dst_host=0x%llx size=0x%llx pat=0x%x) -> 0x%x\n",
              dstHostPa, size, pattern, status);

cleanup:
    if (pMemDesc != NULL)
    {
        memdescFree(pMemDesc);
        memdescDestroy(pMemDesc);
    }

unlock:
    rmGpuGroupLockRelease(gpusLockedMask, GPUS_LOCK_FLAGS_NONE);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * eclipse_rm_ce_blit_p2p -- like eclipse_rm_ce_blit, but the destination is a
 * raw HOST physical address (`dstHostPa`, a peer GPU's BAR1) described as
 * ADDR_SYSMEM. Run on the COMPUTE GPU to copy the compositor dumb buffer
 * (sysmem RAM) into the CONSOLE GPU's scanout FB via PCIe peer-to-peer, without
 * bringing up the console GPU. Both memdescs are ADDR_SYSMEM: src = cacheable
 * RAM, dst = uncacheable peer MMIO.
 */
NV_STATUS eclipse_rm_ce_blit_p2p(
    NvU32 gpuInstance,
    NvU64 dstHostPa,
    NvU64 srcSysmemPa,
    NvU64 size,
    NvU64 *pWorkId)
{
    OBJGPU            *pGpu;
    MemoryManager     *pMemoryManager;
    MEMORY_DESCRIPTOR *pSrcMemDesc    = NULL;
    MEMORY_DESCRIPTOR *pDstMemDesc    = NULL;
    CEUTILS_MEMCOPY_PARAMS params;
    NV_STATUS          status;
    THREAD_STATE_NODE  threadState;
    GPU_MASK           gpusLockedMask = 0;

    if (size == 0 || pWorkId == NULL)
        return NV_ERR_INVALID_ARGUMENT;
    *pWorkId = 0;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);

    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized || !pGpu->bStateLoaded)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }

    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuGroupLockAcquire(pGpu->gpuInstance, GPU_LOCK_GRP_SUBDEVICE,
                                   GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT,
                                   &gpusLockedMask);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);
    if (pMemoryManager == NULL || pMemoryManager->pCeUtils == NULL)
    {
        nv_printf(0, "[eclipse-rm-trace] ce_blit_p2p: pCeUtils missing (gpuStateLoad incomplete?)\n");
        status = NV_ERR_OBJECT_NOT_FOUND;
        goto unlock;
    }

    /* DST: peer GPU BAR1 host physical address as ADDR_SYSMEM, UNCACHED. */
    status = memdescCreate(&pDstMemDesc, pGpu, size, 0, NV_TRUE,
                           ADDR_SYSMEM, NV_MEMORY_UNCACHED, MEMDESC_FLAGS_NONE);
    if (status != NV_OK)
    {
        nv_printf(0, "[eclipse-rm-trace] ce_blit_p2p: DST memdescCreate -> 0x%x\n", status);
        goto cleanup;
    }
    memdescDescribe(pDstMemDesc, ADDR_SYSMEM, dstHostPa, size);

    /* SRC: compositor dumb buffer, cacheable host RAM. */
    status = memdescCreate(&pSrcMemDesc, pGpu, size, 0, NV_TRUE,
                           ADDR_SYSMEM, NV_MEMORY_CACHED, MEMDESC_FLAGS_NONE);
    if (status != NV_OK)
    {
        nv_printf(0, "[eclipse-rm-trace] ce_blit_p2p: SRC memdescCreate -> 0x%x\n", status);
        goto cleanup;
    }
    memdescDescribe(pSrcMemDesc, ADDR_SYSMEM, srcSysmemPa, size);

    osFlushCpuWriteCombineBuffer();

    portMemSet(&params, 0, sizeof(params));
    params.pSrcMemDesc = pSrcMemDesc;
    params.pDstMemDesc = pDstMemDesc;
    params.srcOffset   = 0;
    params.dstOffset   = 0;
    params.length      = size;
    params.flags       = NV0050_CTRL_MEMCOPY_FLAGS_ASYNC; /* wait outside locks */
    status = ceutilsMemcopy(pMemoryManager->pCeUtils, &params);
    if (status == NV_OK)
    {
        *pWorkId = params.submittedWorkId;
        eclipse_ce_stash_locked(gpuInstance, pSrcMemDesc, pDstMemDesc);
        pSrcMemDesc = NULL;
        pDstMemDesc = NULL;
    }
    /* Per-frame serial traces cost ~10 ms at 115200 baud and themselves
     * steal the 60 Hz budget. Log the first two plus every 64th; errors
     * always print (status != NV_OK). */
    {
        static NvU32 s_n = 0;
        NvU32 n = ++s_n;
        if (status != NV_OK || n <= 2 || (n % 64U) == 0)
            nv_printf(0, "[eclipse-rm-trace] ce_blit_p2p: ceutilsMemcopy(src=0x%llx dst_host=0x%llx size=0x%llx) -> 0x%x workId=%llu\n",
                      srcSysmemPa, dstHostPa, size, status, (unsigned long long)*pWorkId);
    }

cleanup:
    if (pDstMemDesc != NULL)
    {
        memdescFree(pDstMemDesc);
        memdescDestroy(pDstMemDesc);
    }
    if (pSrcMemDesc != NULL)
    {
        memdescFree(pSrcMemDesc);
        memdescDestroy(pSrcMemDesc);
    }

unlock:
    rmGpuGroupLockRelease(gpusLockedMask, GPUS_LOCK_FLAGS_NONE);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * eclipse_ce_submit_pitched_2d -- one native Turing CE 2D copy on the
 * persistent CeUtils channel.
 *
 * channelFillCePb hardcodes MULTI_LINE_ENABLE _FALSE and only programs
 * LINE_LENGTH_IN = size (1D).  CHANNEL_PB_INFO has no pitch fields, and
 * the open-gpu-kernel-modules submodule must not be patched, so this
 * Eclipse-local helper pushes TURING_DMA_COPY (C5B5) methods directly:
 *   PITCH_IN / PITCH_OUT / LINE_LENGTH_IN / LINE_COUNT
 *   LAUNCH_DMA SRC/DST_MEMORY_LAYOUT=_PITCH, MULTI_LINE_ENABLE=_TRUE
 *
 * Pushbuffer packing is tight: CeUtils CE_METHOD_SIZE_PER_BLOCK is 0x64
 * (25 dwords).  OFFSET_IN through LINE_COUNT are eight consecutive
 * methods at 0x400..0x41C, pushed as a single INC-8 to fit SET_OBJECT +
 * apertures + semaphore + LAUNCH_DMA + host sema in that 100-byte slot.
 *
 * Completion: CE one-word semaphore (same finishPayloadOffset as
 * channelFillCePb) plus HOST sema so GPFIFO entries recycle.  Caller
 * waits with eclipse_ce_wait_bounded -- never flags=0.
 */
static NV_STATUS eclipse_ce_submit_pitched_2d(
    CeUtils *pCeUtils,
    NvU64    srcPhys,
    NvBool   bSrcLocalFb,
    NvU32    srcPitch,
    NvU64    dstPhys,
    NvBool   bDstLocalFb,
    NvU32    dstPitch,
    NvU32    rowBytes,
    NvU32    lineCount,
    NvU64   *pSubmittedWorkId)
{
    OBJCHANNEL    *pChannel;
    MemoryManager *pMemoryManager;
    NV_STATUS      status;
    NvU32          putIndex = 0;
    NvU32         *pPtr;
    NvU32         *pStartPtr;
    NvU32          methodsLength;
    NvU32          srcPhysMode;
    NvU32          dstPhysMode;
    NvU32          launchDma;
    NvU32          hostSema;
    NvU64          semaAddr;
    NvU32          payload;
    NvBool         bReleaseMapping = NV_FALSE;
    NvU32          transferFlags;

    if (pCeUtils == NULL || pCeUtils->pChannel == NULL || pSubmittedWorkId == NULL)
        return NV_ERR_INVALID_STATE;

    pChannel = pCeUtils->pChannel;
    pMemoryManager = GPU_GET_MEMORY_MANAGER(pChannel->pGpu);
    if (pMemoryManager == NULL)
        return NV_ERR_INVALID_STATE;

    status = channelWaitForFreeEntry(pChannel, &putIndex);
    if (status != NV_OK)
        return status;

    payload = (NvU32)(pCeUtils->lastSubmittedPayload + 1U);
    pCeUtils->lastSubmittedPayload = payload;

    transferFlags = (pChannel->bUseBar1 ? TRANSFER_FLAGS_USE_BAR1 : TRANSFER_FLAGS_NONE) |
                    TRANSFER_FLAGS_SHADOW_ALLOC |
                    TRANSFER_FLAGS_SHADOW_INIT_MEM;

    if (pChannel->pbCpuVA == NULL)
    {
        pChannel->pbCpuVA = memmgrMemDescBeginTransfer(pMemoryManager,
                                                       pChannel->pChannelBufferMemdesc,
                                                       transferFlags);
        bReleaseMapping = NV_TRUE;
    }
    if (pChannel->pbCpuVA == NULL)
        return NV_ERR_GENERIC;

    pPtr = (NvU32 *)((NvU8 *)pChannel->pbCpuVA +
                     (putIndex * pChannel->methodSizePerBlock));
    pStartPtr = pPtr;

    NV_PUSH_INC_1U(RM_SUBCHANNEL, NV906F_SET_OBJECT, pChannel->classEngineID);

    /* SRC: compositor dumb buffer (cached sysmem), or a buffer in this GPU's
     * own VRAM (bSrcLocalFb). DST: this GPU's own VRAM (bDstLocalFb), or a
     * peer GPU's BAR1 (uncached). */
    srcPhysMode = bSrcLocalFb ?
                  DRF_DEF(C5B5, _SET_SRC_PHYS_MODE, _TARGET, _LOCAL_FB) :
                  DRF_DEF(C5B5, _SET_SRC_PHYS_MODE, _TARGET, _COHERENT_SYSMEM);
    dstPhysMode = bDstLocalFb ?
                  DRF_DEF(C5B5, _SET_DST_PHYS_MODE, _TARGET, _LOCAL_FB) :
                  DRF_DEF(C5B5, _SET_DST_PHYS_MODE, _TARGET, _NONCOHERENT_SYSMEM);
    NV_PUSH_INC_2U(RM_SUBCHANNEL,
                   NVC5B5_SET_SRC_PHYS_MODE, srcPhysMode,
                   NVC5B5_SET_DST_PHYS_MODE, dstPhysMode);

    NV_PUSH_DATA(NV_PUSH_METHOD(_INC_METHOD, RM_SUBCHANNEL, NVC5B5_OFFSET_IN_UPPER, 8));
    NV_PUSH_DATA(NvU64_HI32(srcPhys));
    NV_PUSH_DATA(NvU64_LO32(srcPhys));
    NV_PUSH_DATA(NvU64_HI32(dstPhys));
    NV_PUSH_DATA(NvU64_LO32(dstPhys));
    NV_PUSH_DATA(srcPitch);
    NV_PUSH_DATA(dstPitch);
    NV_PUSH_DATA(rowBytes);
    NV_PUSH_DATA(lineCount);

    NV_PUSH_INC_3U(RM_SUBCHANNEL,
                   NVC5B5_SET_SEMAPHORE_A,
                   NvU64_HI32(pChannel->pbGpuVA + pChannel->finishPayloadOffset),
                   NVC5B5_SET_SEMAPHORE_B,
                   NvU64_LO32(pChannel->pbGpuVA + pChannel->finishPayloadOffset),
                   NVC5B5_SET_SEMAPHORE_PAYLOAD, payload);

    launchDma =
        DRF_DEF(C5B5, _LAUNCH_DMA, _DATA_TRANSFER_TYPE, _NON_PIPELINED) |
        DRF_DEF(C5B5, _LAUNCH_DMA, _FLUSH_ENABLE, _TRUE) |
        DRF_DEF(C5B5, _LAUNCH_DMA, _SEMAPHORE_TYPE, _RELEASE_ONE_WORD_SEMAPHORE) |
        DRF_DEF(C5B5, _LAUNCH_DMA, _SRC_MEMORY_LAYOUT, _PITCH) |
        DRF_DEF(C5B5, _LAUNCH_DMA, _DST_MEMORY_LAYOUT, _PITCH) |
        DRF_DEF(C5B5, _LAUNCH_DMA, _MULTI_LINE_ENABLE, _TRUE) |
        DRF_DEF(C5B5, _LAUNCH_DMA, _SRC_TYPE, _PHYSICAL) |
        DRF_DEF(C5B5, _LAUNCH_DMA, _DST_TYPE, _PHYSICAL);
    NV_PUSH_INC_1U(RM_SUBCHANNEL, NVC5B5_LAUNCH_DMA, launchDma);

    hostSema = DRF_DEF(906F, _SEMAPHORED, _OPERATION, _RELEASE) |
               DRF_DEF(906F, _SEMAPHORED, _RELEASE_SIZE, _4BYTE) |
               DRF_DEF(906F, _SEMAPHORED, _RELEASE_WFI, _DIS);
    semaAddr = pChannel->pbGpuVA + pChannel->semaOffset;
    NV_PUSH_INC_4U(RM_SUBCHANNEL,
                   NV906F_SEMAPHOREA, NvU64_HI32(semaAddr),
                   NV906F_SEMAPHOREB, NvU64_LO32(semaAddr),
                   NV906F_SEMAPHOREC, putIndex,
                   NV906F_SEMAPHORED, hostSema);

    methodsLength = (NvU32)((NvU8 *)pPtr - (NvU8 *)pStartPtr);

    if (bReleaseMapping)
    {
        memmgrMemDescEndTransfer(pMemoryManager, pChannel->pChannelBufferMemdesc,
                                 transferFlags);
        pChannel->pbCpuVA = NULL;
    }

    if (methodsLength == 0 || methodsLength > pChannel->methodSizePerBlock)
        return NV_ERR_INVALID_STATE;

    status = channelFillGpFifo(pChannel, putIndex, methodsLength);
    if (status != NV_OK)
        return status;

    pChannel->lastSubmittedEntry = putIndex;
    *pSubmittedWorkId = payload;
    return NV_OK;
}

/*
 * eclipse_rm_ce_blit_p2p_2d -- pitched 2D variant of eclipse_rm_ce_blit_p2p.
 *
 * Copies `lineCount` rows of `rowBytes` bytes from
 *   srcSysmemPa + r * srcPitch  (cacheable host RAM, compositor dumb buffer)
 * to
 *   dstHostPa   + r * dstPitch  (peer GPU BAR1, ADDR_SYSMEM UNCACHED)
 * for r in [0, lineCount) as a SINGLE C5B5 MULTI_LINE CE launch.
 *
 * This eliminates the CPU staging repack: the CE reads directly from the
 * source buffer (fast cached PCIe DMA) and writes to the console GPU's BAR1
 * (fast GPU-initiated PCIe writes), even when src and dst pitches differ.
 * When the console GPU runs it on itself, the destination is its own BAR1
 * and is written as LOCAL_FB at the console's VRAM instead (see below).
 *
 * One ASYNC CE launch. Caller polls with eclipse_rm_ce_poll (100 ms
 * deadline) after dropping RM locks -- never a synchronous RM wait, never
 * a per-row ceutilsMemcopy loop. No memdescs to stash: the 2D path pushes
 * physical addresses directly.
 */
NV_STATUS eclipse_rm_ce_blit_p2p_2d(
    NvU32 gpuInstance,
    NvU64 dstHostPa,
    NvU32 dstPitch,
    NvU64 srcSysmemPa,
    NvU32 srcPitch,
    NvU32 rowBytes,
    NvU32 lineCount,
    NvU64 *pWorkId)
{
    OBJGPU            *pGpu;
    MemoryManager     *pMemoryManager;
    NV_STATUS          status;
    THREAD_STATE_NODE  threadState;
    GPU_MASK           gpusLockedMask = 0;
    NvU64              lastWorkId     = 0;
    NvBool             bDstLocalFb    = NV_FALSE;
    NvBool             bSrcLocalFb    = NV_FALSE;

    if (pWorkId == NULL)
        return NV_ERR_INVALID_ARGUMENT;
    *pWorkId = 0;
    if (rowBytes == 0 || lineCount == 0)
        return NV_ERR_INVALID_ARGUMENT;
    if (rowBytes > srcPitch || rowBytes > dstPitch)
        return NV_ERR_INVALID_ARGUMENT;
    /* PitchIn/PitchOut are signed 32-bit in the DMA-copy .mfs. */
    if (srcPitch > 0x7FFFFFFFU || dstPitch > 0x7FFFFFFFU)
        return NV_ERR_INVALID_ARGUMENT;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);

    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized || !pGpu->bStateLoaded)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }

    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuGroupLockAcquire(pGpu->gpuInstance, GPU_LOCK_GRP_SUBDEVICE,
                                   GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT,
                                   &gpusLockedMask);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);
    if (pMemoryManager == NULL || pMemoryManager->pCeUtils == NULL)
    {
        nv_printf(0, "[eclipse-rm-trace] ce_blit_p2p_2d: pCeUtils missing (gpuStateLoad incomplete?)\n");
        status = NV_ERR_OBJECT_NOT_FOUND;
        goto unlock;
    }

    /*
     * A destination inside this GPU's own BAR1 is its own VRAM: write it as
     * LOCAL_FB. As a sysmem address the copy left the GPU, went up to the
     * root complex and had to be routed back down into the same device's
     * BAR1 -- PCIe peer-to-self, which root complexes need not forward. The
     * copy engine still reported the posted writes done, so the console card
     * presented "OK" frames that never reached the memory it scans. Only the
     * console region is translated (BAR1 offset == VRAM offset there, the
     * mapping eclipse_rm_preserve_bar1_console keeps); anything else in BAR1
     * keeps the old path.
     */
    {
        MEMORY_DESCRIPTOR *pConsole = memmgrGetReservedConsoleMemDesc(pGpu, pMemoryManager);
        NvU64 bar1Base = gpumgrGetGpuPhysFbAddr(pGpu);
        NvU64 extent = (NvU64)(lineCount - 1U) * dstPitch + rowBytes;

        if (pConsole != NULL && dstHostPa >= bar1Base &&
            dstHostPa - bar1Base + extent <= memdescGetSize(pConsole))
        {
            dstHostPa = memdescGetPhysAddr(pConsole, AT_GPU, dstHostPa - bar1Base);
            bDstLocalFb = NV_TRUE;
        }
    }

    /*
     * A source that is a VRAM GEM object's BAR1 mapping (eclipse_rm_gem_map_bar1)
     * is read as LOCAL_FB at its VRAM offset, for the same reason: as a
     * sysmem address it would be a read of this card's own BAR1 over PCIe.
     * One that lives on another card is refused -- that would be a peer read
     * of the other card's BAR1, which root complexes need not forward
     * either -- and the next card in line (the one that owns it) takes it.
     */
    {
        NvU64 srcExtent = (NvU64)(lineCount - 1U) * srcPitch + rowBytes;
        NvU64 delta = 0;
        EclipseGemBar1Slot *pSrc = _eclipse_gem_bar1_find(srcSysmemPa, srcExtent, &delta);

        if (pSrc != NULL && pSrc->gpuInstance != gpuInstance)
        {
            status = NV_ERR_NOT_SUPPORTED;
            goto unlock;
        }
        if (pSrc != NULL)
        {
            srcSysmemPa = memdescGetPhysAddr(pSrc->pMemDesc, AT_GPU, delta);
            bSrcLocalFb = NV_TRUE;
        }
    }

    osFlushCpuWriteCombineBuffer();

    status = eclipse_ce_submit_pitched_2d(pMemoryManager->pCeUtils,
                                          srcSysmemPa, bSrcLocalFb, srcPitch,
                                          dstHostPa, bDstLocalFb, dstPitch,
                                          rowBytes, lineCount,
                                          &lastWorkId);
    if (status == NV_OK)
        *pWorkId = lastWorkId;

    /* Rate-limit: this ran every present and a ~120-char serial line is
     * ~10 ms — enough to turn a 60 Hz present into 30 Hz by itself. */
    {
        static NvU32 s_n = 0;
        NvU32 n = ++s_n;
        if (status != NV_OK || n <= 2 || (n % 64U) == 0)
            nv_printf(0, "[eclipse-rm-trace] ce_blit_p2p_2d: 1 launch rowBytes=%u lines=%u srcPitch=%u dstPitch=%u src=%s 0x%llx dst=%s 0x%llx workId=%llu -> 0x%x\n",
                      rowBytes, lineCount, srcPitch, dstPitch,
                      bSrcLocalFb ? "VRAM" : "sysmem", srcSysmemPa,
                      bDstLocalFb ? "VRAM" : "peer BAR1", dstHostPa, lastWorkId, status);
    }

unlock:
    rmGpuGroupLockRelease(gpusLockedMask, GPUS_LOCK_FLAGS_NONE);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * How a submitted ASYNC CE copy is doing: waited for with bWait, else looked
 * at once, with *pbDone set when it is over. NO RM API lock, NO GPU lock --
 * see eclipse_ce_wait_bounded -- but always under the Rust RmGate. This is an
 * RM entry like any other: its thread state and TLS entries are filed under
 * the current thread, every thread has the same id here, and two of them in
 * at once count the same references and free the same entry twice.
 */
static NV_STATUS eclipse_ce_progress(
    NvU32   gpuInstance,
    NvU64   submittedWorkId,
    NvBool  bWait,
    NvBool *pbDone)
{
    OBJGPU        *pGpu;
    MemoryManager *pMemoryManager;
    NV_STATUS      status;
    THREAD_STATE_NODE threadState;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized || !pGpu->bStateLoaded)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }

    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);
    if (pMemoryManager == NULL || pMemoryManager->pCeUtils == NULL)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return NV_ERR_OBJECT_NOT_FOUND;
    }

    if (bWait)
    {
        status = eclipse_ce_wait_bounded(pMemoryManager, submittedWorkId);
        *pbDone = (status == NV_OK);
    }
    else
    {
        *pbDone = (ceutilsUpdateProgress(pMemoryManager->pCeUtils) >= submittedWorkId);
    }

    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/* Wait for a copy, at most 100 ms, for a caller already inside the RM. */
NV_STATUS eclipse_rm_ce_wait(NvU32 gpuInstance, NvU64 submittedWorkId)
{
    NvBool bDone = NV_FALSE;

    return eclipse_ce_progress(gpuInstance, submittedWorkId, NV_TRUE, &bDone);
}

/*
 * Whether a copy is over. The present path polls with it, entering and leaving
 * the RM each time, so NVK's GEM_NEW gets in while the copy runs.
 */
NV_STATUS eclipse_rm_ce_poll(NvU32 gpuInstance, NvU64 submittedWorkId, NvU32 *pDone)
{
    NvBool bDone = NV_FALSE;
    NV_STATUS status = eclipse_ce_progress(gpuInstance, submittedWorkId, NV_FALSE, &bDone);

    *pDone = bDone;
    return status;
}

/*
 * Free memdescs stashed by a successful eclipse_rm_ce_blit / _p2p submit.
 * Call AFTER the wait for the copy. Takes RM locks (short). No-op if nothing
 * is in flight (the 2D path has no memdescs).
 */
NV_STATUS eclipse_rm_ce_release_inflight(void)
{
    OBJGPU           *pGpu;
    NV_STATUS         status;
    THREAD_STATE_NODE threadState;
    GPU_MASK          gpusLockedMask = 0;
    NvU32             gpuInstance;

    if (!g_eclipseCeInflight.busy)
        return NV_OK;

    gpuInstance = g_eclipseCeInflight.gpuInstance;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return NV_ERR_INVALID_STATE;
    }

    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuGroupLockAcquire(pGpu->gpuInstance, GPU_LOCK_GRP_SUBDEVICE,
                                   GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT,
                                   &gpusLockedMask);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    eclipse_ce_inflight_free_locked();

    rmGpuGroupLockRelease(gpusLockedMask, GPUS_LOCK_FLAGS_NONE);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return NV_OK;
}

/*
 * Console-GPU identity, NVIDIA's own way (osinit.c RmInitNvDevice, run just
 * BEFORE kgspInitRm on Linux -- osinit.c:1831-1862):
 *
 *   RmDeterminePrimaryDevice  -> pGpu->setProperty(PDB_PROP_GPU_PRIMARY_DEVICE)
 *   RmSetConsolePreservationParams
 *       -> pKernelBus->bPreserveBar1ConsoleEnabled (console fb at BAR1 base)
 *       -> pMemoryManager->Ram.ReservedConsoleDispMemSize (aligned console size)
 *
 * Neither ever ran in Eclipse, so on the console GPU the SET_GUEST_SYSTEM_INFO
 * RPC (rpc.c:9577: `rpcInfo->bIsPrimary = pGpu->getProperty(pGpu,
 * PDB_PROP_GPU_PRIMARY_DEVICE)`) told GSP-RM it was a headless secondary --
 * while the UEFI GOP scanout was live in its FB and its VGA decode active.
 * The secondary GPU (for which bIsPrimary=false is TRUE) boots perfectly;
 * the console GPU wedges during the SEC2 GSP-RM resume even with the graphic
 * console fully frozen (KD_GRAPHICS, zero CPU pixel writes) -- so the
 * remaining delta vs. Linux is exactly this mis-declared identity plus the
 * missing console-region reservation. Called by the console GPU's GSP boot (nvidia.rs)
 * before eclipse_rm_init_gsp, i.e. at the same point in the sequence where
 * Linux runs the real thing.
 */
NV_STATUS eclipse_rm_mark_console_gpu(
    NvU32 gpuInstance,
    NvU64 consoleSize,
    NvU8  bConsoleAtBar1Base)
{
    OBJGPU *pGpu;
    KernelBus *pKernelBus;
    MemoryManager *pMemoryManager;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);

    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return NV_ERR_INVALID_ARGUMENT;
    }

    pGpu->setProperty(pGpu, PDB_PROP_GPU_PRIMARY_DEVICE, NV_TRUE);

    /*
     * BAR1-based console (EFI GOP maps the console fb at the start of BAR1,
     * exactly our case): RM keeps a BAR1 mapping alive for it. osinit.c:1004:
     * bPreserveBar1ConsoleEnabled = (fbBaseAddress == nv->fb->cpu_address).
     */
    pKernelBus = GPU_GET_KERNEL_BUS(pGpu);
    if (pKernelBus != NULL && bConsoleAtBar1Base)
    {
        pKernelBus->bPreserveBar1ConsoleEnabled = NV_TRUE;
    }

    /* osinit.c:1017: reserve the console's display memory so nothing (GSP
     * scrubber, heap) allocates over the live scanout surface. */
    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);
    if (pMemoryManager != NULL && consoleSize > 0)
    {
        pMemoryManager->Ram.ReservedConsoleDispMemSize =
            NV_ALIGN_UP(consoleSize, 0x10000);
    }

    nv_printf(0, "[eclipse-rm-trace] mark_console_gpu: PRIMARY_DEVICE set, "
              "preserveBar1Console=%u reservedConsoleDispMem=0x%llx\n",
              (NvU32)(bConsoleAtBar1Base ? 1 : 0),
              (pMemoryManager != NULL) ? pMemoryManager->Ram.ReservedConsoleDispMemSize : 0);

    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return NV_OK;
}

/*
 * Keep the firmware console reachable at the base of BAR1 once the RM puts
 * BAR1 into virtual mode -- the half of Linux's RmSetConsolePreservationParams
 * that matters after the GSP boot, without the half that changes it.
 *
 * kbusInitBar1 (kbusStatePostLoad, i.e. inside gpuStateLoad) switches BAR1 to
 * virtual mode. On Linux it first maps the console memdesc at BAR1 offset 0
 * when bPreserveBar1ConsoleEnabled is set, because efifb keeps drawing at the
 * base of BAR1. Eclipse never set it on the console card, so after the state
 * load nothing was mapped there while the kernel console kept drawing there:
 * a BAR1 MMU fault. Linux's RM answers that fault by rebinding BAR1
 * (kern_gmmu_gv100.c); Eclipse services no GPU interrupts, so BAR1 stayed
 * faulted and every later BAR1 access read 0xBAD0ACxx -- the USERD GPPut/GPGet
 * of every channel on that card included, which is why its channels looked
 * full and executed nothing, and why nvkms's LUT mapping read garbage.
 *
 * Only the BAR1 mapping is taken from Linux here: PRIMARY_DEVICE and
 * ReservedConsoleDispMemSize, which eclipse_rm_mark_console_gpu sets before
 * the GSP boot (the retired nvidia.console_preserve), stay off. The console memdesc is
 * described at VRAM offset 0, where the firmware framebuffer at the base of
 * BAR1 lives while BAR1 is still the firmware's linear window, the same
 * description memmgrAllocateConsoleRegion_GM107 makes and
 * eclipse_nvkms_describe_console used to make later (it now finds this one).
 * Must run after the RM attach and before gpuStateLoad.
 */
NV_STATUS eclipse_rm_preserve_bar1_console(NvU32 gpuInstance, NvU64 consoleSize)
{
    OBJGPU *pGpu;
    KernelBus *pKernelBus;
    MemoryManager *pMemoryManager;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    NvU64 size;

    if (consoleSize == 0)
        return NV_ERR_INVALID_ARGUMENT;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pGpu = gpumgrGetGpu(gpuInstance);
    pKernelBus = (pGpu != NULL) ? GPU_GET_KERNEL_BUS(pGpu) : NULL;
    pMemoryManager = (pGpu != NULL) ? GPU_GET_MEMORY_MANAGER(pGpu) : NULL;
    if (pKernelBus == NULL || pMemoryManager == NULL)
    {
        status = NV_ERR_INVALID_ARGUMENT;
    }
    else if (memmgrGetReservedConsoleMemDesc(pGpu, pMemoryManager) == NULL)
    {
        /* osinit.c's NV_ALIGN_UP(fbConsoleSize, 0x10000). */
        size = NV_ALIGN_UP(consoleSize, 0x10000);
        status = memdescCreate(&pMemoryManager->pReservedConsoleMemDesc, pGpu,
                               size, RM_PAGE_SIZE_64K, NV_TRUE, ADDR_FBMEM,
                               NV_MEMORY_UNCACHED,
                               MEMDESC_FLAGS_SKIP_RESOURCE_COMPUTE);
        if (status == NV_OK)
        {
            memdescDescribe(pMemoryManager->pReservedConsoleMemDesc, ADDR_FBMEM,
                            0, size);
            memdescSetPageSize(pMemoryManager->pReservedConsoleMemDesc,
                               AT_GPU, RM_PAGE_SIZE);
        }
    }
    if (status == NV_OK)
        pKernelBus->bPreserveBar1ConsoleEnabled = NV_TRUE;

    nv_printf(0, "[eclipse-rm-trace] preserve_bar1_console: 0x%llx bytes of VRAM 0 at BAR1 0 -> 0x%x\n",
              consoleSize, status);

    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * What the MMU latched for a BAR1 fault, and whether BAR1 was rebound.
 * Mirrored by `Bar1Fault` in src/rm_init.rs.
 */
typedef struct EclipseBar1Fault
{
    NvU32 bar1Block;   /* NV_VIRTUAL_FUNCTION_PRIV_BAR1_BLOCK */
    NvU32 status;      /* NV_VIRTUAL_FUNCTION_PRIV_MMU_FAULT_STATUS */
    NvU32 addrLo;      /* ..._MMU_FAULT_ADDR_LO: the faulting VA */
    NvU32 addrHi;      /* ..._MMU_FAULT_ADDR_HI */
    NvU32 instLo;      /* ..._MMU_FAULT_INST_LO: whose instance block */
    NvU32 info;        /* ..._MMU_FAULT_INFO: engine, client, access */
    NvU32 rebindStatus;/* kbusBar1InstBlkBind; ~0 when no rebind was needed */
    NvU32 bindStatus;  /* NV_VIRTUAL_FUNCTION_PRIV_BIND_STATUS, before any rebind */
    NvU32 bindStatusAfter; /* the same after the rebind; ~0 when none ran */
    NvU32 flags;       /* ECLIPSE_BAR1_* below */
    NvU32 bar1Word;    /* VRAM 0 read by the CPU through BAR1 0, before any rebind */
    NvU32 vramWord;    /* VRAM 0 read through the BAR0 PRAMIN window */
    NvU32 bar1WordAfter; /* through BAR1 0 again after the rebind; ~0 when none */
    NvU32 pad[3];
} EclipseBar1Fault;

/* EclipseBar1Fault.flags. */
#define ECLIPSE_BAR1_CONSOLE_REQUESTED 0x1U /* bPreserveBar1ConsoleEnabled */
#define ECLIPSE_BAR1_CONSOLE_MAPPED    0x2U /* bBar1ConsolePreserved: kbusInitBar1 mapped it */
#define ECLIPSE_BAR1_PROBED            0x4U /* bar1Word and vramWord were read */
#define ECLIPSE_BAR1_PHYSICAL          0x8U /* BAR1 in physical mode */

/* NV_VIRTUAL_FUNCTION_PRIV_* (published/turing/tu102/dev_vm.h). */
#define ECLIPSE_VF_BAR1_BLOCK          0x00000F40
#define ECLIPSE_VF_MMU_FAULT_ADDR_LO   0x00003080
#define ECLIPSE_VF_MMU_FAULT_ADDR_HI   0x00003084
#define ECLIPSE_VF_MMU_FAULT_INST_LO   0x00003088
#define ECLIPSE_VF_MMU_FAULT_INFO      0x00003090
#define ECLIPSE_VF_MMU_FAULT_STATUS    0x00003094
/* MMU_FAULT_STATUS: VALID is 31:31; 3:0 are the DROPPED_BAR1/BAR2 _PHYS/_VIRT
 * bits, set when a BAR fault arrived while one was already latched. All are
 * write-1-to-clear (published/volta/gv100/dev_fb.h). */
#define ECLIPSE_MMU_FAULT_VALID        0x80000000U
#define ECLIPSE_MMU_FAULT_DROPPED_BARS 0x0000000FU
/* What a BAR access answers when the GPU could not complete it. */
#define ECLIPSE_BAR1_PRI_ERROR(v)      (((v) & 0xFFFFFF00U) == 0xBAD0AC00U)

/*
 * VRAM offset 0 read by the CPU through BAR1 offset 0. Only called when
 * kbusInitBar1 mapped the console there: anywhere unmapped, the read itself
 * would fault BAR1.
 */
static NvU32 eclipse_bar1_word0(OBJGPU *pGpu)
{
    NvP64 va = NvP64_NULL;
    NvU32 value = ~0U;

    if (osMapPciMemoryKernel64(pGpu, gpumgrGetGpuPhysFbAddr(pGpu), 4,
                               NV_PROTECT_READABLE, &va,
                               NV_MEMORY_UNCACHED) == NV_OK && va != NvP64_NULL)
    {
        value = *KERNEL_POINTER_FROM_NvP64(const volatile NvU32 *, va);
        osUnmapPciMemoryKernel64(pGpu, va);
    }
    return value;
}

/*
 * The BAR fault branch of kgmmuServicePriFaults_GV100, which Eclipse never
 * runs because it services no GPU interrupts: if the MMU has latched a fault
 * (or dropped a BAR fault behind one), rebind BAR1 -- "BAR1 MMU Fault ... do a
 * rebind of bar1" -- and clear what was latched. A BAR1 that took a fault
 * keeps answering every access with the 0xBAD0ACxx PRI-error sentinel until
 * it is rebound, and on the console card that is every channel's USERD.
 * Always fills pOut, so a caller can log what the MMU held even when nothing
 * needed doing.
 */
NV_STATUS eclipse_rm_bar1_recover(NvU32 gpuInstance, EclipseBar1Fault *pOut)
{
    OBJGPU *pGpu;
    KernelBus *pKernelBus;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;

    if (pOut == NULL)
        return NV_ERR_INVALID_ARGUMENT;
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->rebindStatus = 0xFFFFFFFF;
    pOut->bindStatusAfter = 0xFFFFFFFF;
    pOut->bar1WordAfter = 0xFFFFFFFF;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
        goto out_vis;
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
        goto out_api;

    pGpu = gpumgrGetGpu(gpuInstance);
    pKernelBus = (pGpu != NULL) ? GPU_GET_KERNEL_BUS(pGpu) : NULL;
    if (pKernelBus == NULL || !pGpu->gspRmInitialized)
    {
        status = (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
        goto out_gpu;
    }

    pOut->bar1Block = GPU_VREG_RD32(pGpu, ECLIPSE_VF_BAR1_BLOCK);
    pOut->status = GPU_VREG_RD32(pGpu, ECLIPSE_VF_MMU_FAULT_STATUS);
    pOut->addrLo = GPU_VREG_RD32(pGpu, ECLIPSE_VF_MMU_FAULT_ADDR_LO);
    pOut->addrHi = GPU_VREG_RD32(pGpu, ECLIPSE_VF_MMU_FAULT_ADDR_HI);
    pOut->instLo = GPU_VREG_RD32(pGpu, ECLIPSE_VF_MMU_FAULT_INST_LO);
    pOut->info = GPU_VREG_RD32(pGpu, ECLIPSE_VF_MMU_FAULT_INFO);
    pOut->bindStatus = GPU_VREG_RD32(pGpu, NV_VIRTUAL_FUNCTION_PRIV_BIND_STATUS);
    if (kbusIsPreserveBar1ConsoleEnabled(pKernelBus))
        pOut->flags |= ECLIPSE_BAR1_CONSOLE_REQUESTED;
    if (pKernelBus->bBar1ConsolePreserved)
        pOut->flags |= ECLIPSE_BAR1_CONSOLE_MAPPED;
    if (kbusIsBar1PhysicalModeEnabled(pKernelBus))
        pOut->flags |= ECLIPSE_BAR1_PHYSICAL;

    /*
     * Whether BAR1 reaches VRAM at all: VRAM 0 through BAR1 0, where the
     * console is mapped, against the same word through PRAMIN, which does not
     * go through BAR1. A GSP-RM that serviced the fault itself has already
     * cleared VALID, so a dead BAR1 can show up here and nowhere else.
     */
    if (pOut->flags & ECLIPSE_BAR1_CONSOLE_MAPPED)
    {
        pOut->bar1Word = eclipse_bar1_word0(pGpu);
        if (kbusMemAccessBar0Window_HAL(pGpu, pKernelBus, 0, &pOut->vramWord, 4,
                                        NV_TRUE, ADDR_FBMEM) != NV_OK)
            pOut->vramWord = ~0U;
        pOut->flags |= ECLIPSE_BAR1_PROBED;
    }

    if ((pOut->status & (ECLIPSE_MMU_FAULT_VALID | ECLIPSE_MMU_FAULT_DROPPED_BARS)) ||
        ((pOut->flags & ECLIPSE_BAR1_PROBED) && ECLIPSE_BAR1_PRI_ERROR(pOut->bar1Word)))
    {
        pOut->rebindStatus = kbusBar1InstBlkBind_HAL(pGpu, pKernelBus);
        pOut->bindStatusAfter = GPU_VREG_RD32(pGpu, NV_VIRTUAL_FUNCTION_PRIV_BIND_STATUS);
        if (pOut->status & (ECLIPSE_MMU_FAULT_VALID | ECLIPSE_MMU_FAULT_DROPPED_BARS))
            GPU_VREG_WR32(pGpu, ECLIPSE_VF_MMU_FAULT_STATUS,
                          pOut->status & (ECLIPSE_MMU_FAULT_VALID | ECLIPSE_MMU_FAULT_DROPPED_BARS));
        if (pOut->flags & ECLIPSE_BAR1_PROBED)
            pOut->bar1WordAfter = eclipse_bar1_word0(pGpu);
        nv_printf(0, "[eclipse-rm-trace] bar1_recover: status=0x%x addr=0x%x%08x inst=0x%x "
                     "info=0x%x bind=0x%x bar1=0x%x vram=0x%x -> rebind 0x%x bind=0x%x bar1=0x%x\n",
                  pOut->status, pOut->addrHi, pOut->addrLo, pOut->instLo, pOut->info,
                  pOut->bindStatus, pOut->bar1Word, pOut->vramWord, pOut->rebindStatus,
                  pOut->bindStatusAfter, pOut->bar1WordAfter);
    }

out_gpu:
    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
out_api:
    rmapiLockRelease();
out_vis:
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/* ===================================================================
 * DRM: real EDID / connector query via the RM's NV04_DISPLAY_COMMON.
 *
 * Borrows the RM's internal NV04_DISPLAY_COMMON (0x0073) handle pair --
 * allocating it on demand on the console GPU -- then asks the GSP-resident
 * display RM: which outputs exist (GET_SUPPORTED
 * displayMask + which support DDC), which are connected (GET_CONNECT_
 * STATE), and reads the EDID of the first connected one (GET_EDID_V2).
 * Everything is ROUTED through the live RM -- no register bit-banging.
 * On the headless compute GPU this reports "0 connected" (its own real
 * answer); on a GPU with a monitor it returns the panel's EDID head
 * (00 FF..FF 00 magic + PNP manufacturer id + product code), which then
 * feeds DRM get_connector. Read-only: never programs the display engine.
 * =================================================================== */
typedef struct EclipseGrEdid
{
    NvU32 allocStatus;      /* NV04_DISPLAY_COMMON alloc                */
    NvU32 supportedStatus;
    NvU32 displayMask;      /* outputs that physically exist            */
    NvU32 displayMaskDDC;   /* subset that supports DDC/EDID            */
    NvU32 connectStatus;
    NvU32 connectedMask;    /* outputs with something plugged in        */
    NvU32 edidStatus;
    NvU32 edidDisplayId;    /* the display whose EDID we read           */
    NvU32 edidSize;
    NvU32 edidValid;        /* 1 = 00 FF FF FF FF FF FF 00 header seen   */
    NvU8  edidHead[32];     /* header + PNP id + product + serial + date */
    /* Physical connector type per output (GET_CONNECTOR_DATA 0x730250). */
#define ECLIPSE_EDID_MAX_OUTS 16
    NvU32 connTypeStatus;   /* first error, else NV_OK; 0xFFFFFFFF = not reached */
    NvU32 connTypeCount;
    NvU32 connTypeDisplayId[ECLIPSE_EDID_MAX_OUTS];
    NvU32 connType[ECLIPSE_EDID_MAX_OUTS]; /* NV0073_CTRL_SPECIFIC_CONNECTOR_DATA_TYPE_* */
} EclipseGrEdid;

/*
 * Per-GPU cache: both TU106s register a DRM driver and /proc/gpuedid
 * queries each with its own gpuInstance -- a single global here would
 * replay GPU A's connectors/EDID as GPU B's answer.
 */
static NvBool        g_edidDone[NV_MAX_DEVICES];
static EclipseGrEdid g_edidCache[NV_MAX_DEVICES];
/*
 * One-shot latch for the on-demand kdispAllocateCommonHandle: its failure
 * path leaks the freshly-allocated client/device/subdevice trio
 * (kern_disp.c NV_ASSERT_OR_RETURN quirk), so a persistently failing alloc
 * must run once per boot, not once per proc chunk read.
 */
static NvBool        g_edidAllocTried[NV_MAX_DEVICES];

NV_STATUS eclipse_rm_edid(NvU32 gpuInstance, EclipseGrEdid *pOut)
{
    OBJGPU *pGpu;
    RM_API *pRmApi;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    GPU_MASK gpusLockedMask = 0;
    KernelDisplay *pKernelDisplay;
    NvHandle hDispClient;
    NvHandle hDispCommon;

    if (pOut == NULL || gpuInstance >= NV_MAX_DEVICES)
        return NV_ERR_INVALID_ARGUMENT;

    /*
     * Idempotent: busybox `cat` reads /proc in 4KB chunks, re-invoking the
     * content generator (and hence this query) several times. Do the real
     * RM work exactly once per boot per GPU and replay the cached result.
     */
    if (g_edidDone[gpuInstance])
    {
        *pOut = g_edidCache[gpuInstance];
        return NV_OK;
    }

    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->allocStatus     = 0xFFFFFFFF;
    pOut->supportedStatus = 0xFFFFFFFF;
    pOut->connectStatus   = 0xFFFFFFFF;
    pOut->edidStatus      = 0xFFFFFFFF;
    pOut->connTypeStatus  = 0xFFFFFFFF;

    /*
     * No step-16 gate here: this query never touches the GR ladder's
     * client/device -- it borrows the RM's own KernelDisplay handle pair
     * (below). The real precondition is a GSP-booted GPU, checked right
     * after. Gating on g_grAllocDone[gpuInstance] made HDMI audio depend on a GL client
     * having run CHANNEL_ALLOC: on a text console, or under a pixman
     * compositor, nothing ever runs step16, every edid() came back
     * NV_ERR_INVALID_STATE, and the monitor's ELD was never pushed.
     */

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    /*
     * ALL-GPUs lock (not just this subdevice's): the on-demand
     * kdispAllocateCommonHandle below constructs an RM client, and
     * clientConstruct (client.c:163, r18) asserts unless the thread either
     * owns ALL GPU locks or none -- a partial group lock trips the
     * deadlock-prevention 0x1A. kdispStatePreInitLocked, the RM's own
     * caller, runs under the gpumgr wrappers' all-GPUs lock; replicate
     * that exact context.
     */
    status = rmGpuGroupLockAcquire(pGpu->gpuInstance, GPU_LOCK_GRP_ALL,
                                   GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT,
                                   &gpusLockedMask);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pRmApi = rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL);

    /*
     * NV04_DISPLAY_COMMON is effectively one-per-GPU: the RM's KernelDisplay
     * allocates its own DispCommon in kdispStatePreInitLocked
     * (kdispAllocateCommonHandle, kern_disp.c), and a second alloc came back
     * NV_ERR_STATE_IN_USE (0x63) on hardware -- the collision is enforced on
     * the GSP/physical side of the RPCed alloc (the CPU-side alloc_free.c
     * single-instance check is only per-parent-Device). Instead, borrow the
     * RM's internal handle pair -- exactly what the RM itself uses to issue
     * NV0073 controls (see kdispGetSupportedDisplayMask /
     * kdispIsDisplayConnected).
     */
    pKernelDisplay = GPU_GET_KERNEL_DISPLAY(pGpu);
    if (pKernelDisplay == NULL)
    {
        /* No display engine on this GPU (headless secondary). */
        pOut->allocStatus = NV_ERR_NOT_SUPPORTED;
        nv_printf(0, "[eclipse-rm-trace] edid: no KernelDisplay on this GPU (headless)\n");
        status = NV_OK;
        goto unlock;
    }
    hDispClient = kdispGetInternalClientHandle(pKernelDisplay);
    hDispCommon = kdispGetDispCommonHandle(pKernelDisplay);
    if (hDispClient == 0 || hDispCommon == 0)
    {
        /*
         * The RM normally creates the internal DispCommon pair in
         * kdispStatePreInitLocked, but on the console GPU the CPU-side
         * state chain hangs after the EXP1c PDISP reset (run r17) -- and
         * the display controls don't actually need it: they are
         * ROUTE_TO_PHYSICAL RPCs served by the GSP, whose own display
         * state has been live since kgspInitRm. Create the handle pair on
         * demand with the RM's own allocator (an object alloc that RPCs to
         * the GSP; our held locks match kdispStatePreInitLocked's calling
         * context).
         */
        if (!g_edidAllocTried[gpuInstance])
        {
            NV_STATUS allocSt;
            g_edidAllocTried[gpuInstance] = NV_TRUE;
            allocSt = kdispAllocateCommonHandle(pGpu, pKernelDisplay);
            hDispClient = kdispGetInternalClientHandle(pKernelDisplay);
            hDispCommon = kdispGetDispCommonHandle(pKernelDisplay);
            /*
             * NOTE: the RM returns NV_FALSE (== 0 == NV_OK) on its failure
             * paths here, so ret is meaningless -- the re-read handles are
             * the only truth.
             */
            nv_printf(0, "[eclipse-rm-trace] edid: kdispAllocateCommonHandle on demand -> ret=0x%x client=0x%x common=0x%x\n",
                      allocSt, hDispClient, hDispCommon);
        }
    }
    if (hDispClient == 0 || hDispCommon == 0)
    {
        pOut->allocStatus = NV_ERR_INVALID_STATE;
        nv_printf(0, "[eclipse-rm-trace] edid: RM DispCommon not initialized (client=0x%x common=0x%x)\n",
                  hDispClient, hDispCommon);
        status = NV_OK;
        goto unlock;
    }
    pOut->allocStatus = NV_OK; /* have a usable DispCommon handle */
    nv_printf(0, "[eclipse-rm-trace] edid: reuse RM DispCommon (client=0x%x common=0x%x)\n",
              hDispClient, hDispCommon);

    {
        NV0073_CTRL_SYSTEM_GET_SUPPORTED_PARAMS sp;
        portMemSet(&sp, 0, sizeof(sp));
        pOut->supportedStatus = pRmApi->Control(pRmApi, hDispClient, hDispCommon,
                                                NV0073_CTRL_CMD_SYSTEM_GET_SUPPORTED,
                                                &sp, sizeof(sp));
        pOut->displayMask    = sp.displayMask;
        pOut->displayMaskDDC = sp.displayMaskDDC;
        nv_printf(0, "[eclipse-rm-trace] edid: GET_SUPPORTED -> 0x%x mask=0x%x ddc=0x%x\n",
                  pOut->supportedStatus, sp.displayMask, sp.displayMaskDDC);
    }
    {
        NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_PARAMS cs;
        portMemSet(&cs, 0, sizeof(cs));
        cs.displayMask = pOut->displayMask;
        cs.flags = NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS_METHOD_CACHED;
        pOut->connectStatus = pRmApi->Control(pRmApi, hDispClient, hDispCommon,
                                              NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE,
                                              &cs, sizeof(cs));
        pOut->connectedMask = cs.displayMask;
        nv_printf(0, "[eclipse-rm-trace] edid: GET_CONNECT_STATE -> 0x%x connected=0x%x\n",
                  pOut->connectStatus, cs.displayMask);
        /*
         * _METHOD_CACHED returns the GSP's LAST detection pass. On the
         * console GPU nobody (no nvkms, no CPU-side display client) has
         * ever run one, so an empty cache reads back as "0 connected" even
         * with the monitor physically plugged in -- and that false negative
         * would then be cached for the boot. When the cached answer is
         * empty but DDC-capable outputs exist, run a REAL detection
         * (_METHOD_DEFAULT), honoring the documented
         * NVOS_STATUS_ERROR_RETRY/retryTimeMs handshake, bounded.
         */
        if (pOut->connectStatus == NV_OK && pOut->connectedMask == 0 &&
            pOut->displayMaskDDC != 0)
        {
            NvU32 attempt;
            for (attempt = 0; attempt < 4; attempt++)
            {
                portMemSet(&cs, 0, sizeof(cs));
                cs.displayMask = pOut->displayMask;
                cs.flags = NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS_METHOD_DEFAULT;
                pOut->connectStatus = pRmApi->Control(pRmApi, hDispClient, hDispCommon,
                                                      NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE,
                                                      &cs, sizeof(cs));
                nv_printf(0, "[eclipse-rm-trace] edid: GET_CONNECT_STATE(real detect, try %u) -> 0x%x connected=0x%x retryMs=%u\n",
                          attempt, pOut->connectStatus, cs.displayMask, cs.retryTimeMs);
                if (pOut->connectStatus != NV_ERR_TIMEOUT_RETRY)
                {
                    pOut->connectedMask = cs.displayMask;
                    break;
                }
                osDelay((cs.retryTimeMs != 0 && cs.retryTimeMs < 500) ? cs.retryTimeMs : 100);
            }
        }
    }
    if (pOut->connectStatus == NV_OK && pOut->connectedMask != 0)
    {
        NvU32 did = pOut->connectedMask & (0U - pOut->connectedMask); /* lowest set bit */
        NV0073_CTRL_SPECIFIC_GET_EDID_V2_PARAMS *ep =
            portMemAllocNonPaged(sizeof(*ep));
        if (ep != NULL)
        {
            portMemSet(ep, 0, sizeof(*ep));
            ep->displayId  = did;
            ep->bufferSize = NV0073_CTRL_SPECIFIC_GET_EDID_MAX_EDID_BYTES;
            pOut->edidStatus = pRmApi->Control(pRmApi, hDispClient, hDispCommon,
                                               NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2,
                                               ep, sizeof(*ep));
            pOut->edidDisplayId = did;
            pOut->edidSize      = ep->bufferSize;
            if (pOut->edidStatus == NV_OK && ep->bufferSize >= 32)
            {
                NvU32 b;
                for (b = 0; b < 32; b++)
                    pOut->edidHead[b] = ep->edidBuffer[b];
                /* Full EDID 1.x header: 00 FF FF FF FF FF FF 00 */
                pOut->edidValid = (ep->edidBuffer[0] == 0x00 &&
                                   ep->edidBuffer[7] == 0x00) ? 1 : 0;
                for (b = 1; b <= 6; b++)
                    if (ep->edidBuffer[b] != 0xFF)
                        pOut->edidValid = 0;
            }
            nv_printf(0, "[eclipse-rm-trace] edid: GET_EDID id=0x%x -> 0x%x size=%u valid=%u mfg=%02x%02x prod=%02x%02x\n",
                      did, pOut->edidStatus, pOut->edidSize, pOut->edidValid,
                      pOut->edidHead[8], pOut->edidHead[9],
                      pOut->edidHead[10], pOut->edidHead[11]);
            portMemFree(ep);
        }
        else
        {
            pOut->edidStatus = NV_ERR_NO_MEMORY;
        }
    }
    /*
     * Physical connector type of every output (DP/HDMI/DVI/...), one
     * GET_CONNECTOR_DATA per displayId bit -- the control only accepts a
     * single display per call. Read-only, same proven handle pair.
     */
    if (pOut->supportedStatus == NV_OK && pOut->displayMask != 0)
    {
        NvU32 rem = pOut->displayMask;
        while (rem != 0 && pOut->connTypeCount < ECLIPSE_EDID_MAX_OUTS)
        {
            NvU32 did = rem & (0U - rem); /* lowest set bit */
            NV_STATUS ctStatus;
            NV0073_CTRL_SPECIFIC_GET_CONNECTOR_DATA_PARAMS cd;
            portMemSet(&cd, 0, sizeof(cd));
            cd.displayId = did;
            ctStatus = pRmApi->Control(pRmApi, hDispClient, hDispCommon,
                                       NV0073_CTRL_CMD_SPECIFIC_GET_CONNECTOR_DATA,
                                       &cd, sizeof(cd));
            /* Keep the first error so a partial failure is visible. */
            if (pOut->connTypeStatus == 0xFFFFFFFF || pOut->connTypeStatus == NV_OK)
                pOut->connTypeStatus = ctStatus;
            pOut->connTypeDisplayId[pOut->connTypeCount] = did;
            pOut->connType[pOut->connTypeCount] =
                (ctStatus == NV_OK && cd.count > 0) ? cd.data[0].type : 0xFFFFFFFF;
            nv_printf(0, "[eclipse-rm-trace] edid: CONNECTOR_DATA id=0x%x -> 0x%x count=%u type=0x%x\n",
                      did, ctStatus, cd.count,
                      pOut->connType[pOut->connTypeCount]);
            pOut->connTypeCount++;
            rem &= rem - 1;
        }
    }
    status = NV_OK;

unlock:
    rmGpuGroupLockRelease(gpusLockedMask, GPUS_LOCK_FLAGS_NONE);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);

    /*
     * Cache the outcome so subsequent proc reads replay it verbatim -- but
     * ONLY when the query actually ran (we had a usable DispCommon handle).
     * The transient early-outs (no KernelDisplay yet, handles not populated
     * because gpuStatePreInit hasn't run) must NOT be cached: the r16 run
     * proved the handles appear later in the same boot (step14 stage 4),
     * and a cached miss would shadow them for the rest of the boot.
     */
    if (status == NV_OK && pOut->allocStatus == NV_OK &&
        pOut->supportedStatus == NV_OK && pOut->connectStatus == NV_OK &&
        pOut->edidStatus != NV_ERR_TIMEOUT &&
        pOut->edidStatus != NV_ERR_TIMEOUT_RETRY)
    {
        g_edidCache[gpuInstance] = *pOut;
        g_edidDone[gpuInstance]  = NV_TRUE;
    }
    return status;
}

/*
 * Which outputs have a monitor now: one real detection pass
 * (GET_CONNECT_STATE _METHOD_DEFAULT) over the outputs eclipse_rm_edid
 * found, nothing else -- no EDID read, no trace line. The DRM side's output
 * poll (Linux's drm_kms_helper_poll) runs it every few seconds to see a
 * monitor come or go. NV_ERR_INVALID_STATE until eclipse_rm_edid has a
 * cached answer for this GPU (the outputs and the DispCommon pair).
 */
NV_STATUS eclipse_rm_connect_state(NvU32 gpuInstance, NvU32 *pConnected)
{
    OBJGPU *pGpu;
    RM_API *pRmApi;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    GPU_MASK gpusLockedMask = 0;
    KernelDisplay *pKernelDisplay;
    NvHandle hDispClient, hDispCommon;
    NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_PARAMS cs;
    NvU32 attempt;

    if (pConnected == NULL || gpuInstance >= NV_MAX_DEVICES)
        return NV_ERR_INVALID_ARGUMENT;
    if (!g_edidDone[gpuInstance] || g_edidCache[gpuInstance].displayMask == 0)
        return NV_ERR_INVALID_STATE;

    /* Same lock/visibility context as eclipse_rm_edid. */
    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuGroupLockAcquire(pGpu->gpuInstance, GPU_LOCK_GRP_ALL,
                                   GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT,
                                   &gpusLockedMask);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pRmApi = rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL);
    pKernelDisplay = GPU_GET_KERNEL_DISPLAY(pGpu);
    hDispClient = pKernelDisplay ? kdispGetInternalClientHandle(pKernelDisplay) : 0;
    hDispCommon = pKernelDisplay ? kdispGetDispCommonHandle(pKernelDisplay) : 0;
    status = NV_ERR_INVALID_STATE;
    if (hDispClient != 0 && hDispCommon != 0)
    {
        /* The documented NVOS_STATUS_ERROR_RETRY handshake, bounded, as in
         * eclipse_rm_edid. */
        for (attempt = 0; attempt < 4; attempt++)
        {
            portMemSet(&cs, 0, sizeof(cs));
            cs.displayMask = g_edidCache[gpuInstance].displayMask;
            cs.flags = NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS_METHOD_DEFAULT;
            status = pRmApi->Control(pRmApi, hDispClient, hDispCommon,
                                     NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE,
                                     &cs, sizeof(cs));
            if (status != NV_ERR_TIMEOUT_RETRY)
                break;
            osDelay((cs.retryTimeMs != 0 && cs.retryTimeMs < 500) ? cs.retryTimeMs : 100);
        }
        if (status == NV_OK)
            *pConnected = cs.displayMask;
    }

    rmGpuGroupLockRelease(gpusLockedMask, GPUS_LOCK_FLAGS_NONE);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * A monitor came or went: the next eclipse_rm_edid queries the RM again
 * instead of replaying the boot's answer, so the connected mask and the
 * EDID are the new monitor's (Linux re-reads the EDID on every detect).
 */
void eclipse_rm_edid_forget(NvU32 gpuInstance)
{
    if (gpuInstance < NV_MAX_DEVICES)
        g_edidDone[gpuInstance] = NV_FALSE;
}

/* ===================================================================
 * HDMI/DP audio enable: push the monitor's ELD to the GPU's HDA codec
 * and turn on audio packet transmission for the connected outputs.
 *
 * The UEFI GOP set the display mode at boot but never enables audio,
 * so the HDA function's codec pins sit at PD=0/ELDV=0 and the SF sends
 * no audio packets. Mirrors what nvkms does post-modeset
 * (nvkms-hdmi.c nvHdmiDpEnableDisableAudio + RmSetELDAudioCaps):
 *   1. GET_EDID_V2 for the display,
 *   2. build the ELD (same nvkms FillELDBuffer layout) from the EDID's
 *      CEA-861 extension (SADs, speaker allocation, monitor name),
 *   3. HDMI: NV0073_CTRL_CMD_SPECIFIC_SET_HDMI_ENABLE (audio engine),
 *   4. NV0073_CTRL_CMD_DFP_SET_ELD_AUDIO_CAPS with PD=1, ELDV=1,
 *      deviceEntry 0 (the SST/HDMI default entry, see nvkms
 *      GetAudioDeviceEntry),
 *   5. NV0073_CTRL_CMD_DFP_SET_AUDIO_ENABLE (audio stream packets on),
 *   6. HDMI: SET_HDMI_AUDIO_MUTESTREAM unmute + GCP un-mute
 *      (nvkms EnableHdmiAudio / SetHdmiAudioMute); DP: DP_SET_AUDIO_MUTESTREAM
 *      unmute (nvkms SetDpAudioEnable).
 * Steps 5/6 are best-effort: statuses are reported, not fatal.
 * =================================================================== */
typedef struct EclipseHdmiAudioOut
{
    NvU32 attemptedMask;   /* displayIds we tried to enable            */
    NvU32 eldOkMask;       /* SET_ELD_AUDIO_CAPS returned NV_OK        */
    NvU32 enableOkMask;    /* SET_AUDIO_ENABLE returned NV_OK          */
    NvU32 gcpOkMask;       /* GCP un-mute returned NV_OK               */
    NvU32 lastEldStatus;
    NvU32 lastEnableStatus;
    NvU32 sadCount;        /* SADs found for the last display          */
    NvU32 maxFreq;         /* NV0073 max-freq code for the last display */
} EclipseHdmiAudioOut;

static NvBool             g_hdmiAudioDone[NV_MAX_DEVICES];
static EclipseHdmiAudioOut g_hdmiAudioCache[NV_MAX_DEVICES];

/*
 * Build a 96-byte ELD from a raw EDID, using the exact field layout nvkms'
 * FillELDBuffer produces (ELD version 2; baseline block at offset 4). If
 * the EDID carries no CEA audio descriptors, a default 2-channel LPCM
 * 32/44.1/48 kHz SAD is used so a sink with "basic audio" still plays.
 * Returns the maxFreqSupported code and SAD count through the out params.
 */
static void eclipse_build_eld(const NvU8 *edid, NvU32 edidLen, NvU32 displayId,
                              NvBool isDp, NvU8 *eld /* 96, zeroed */,
                              NvU32 *pMaxFreq, NvU32 *pSadCount)
{
    NvU8  sads[15 * 3];
    NvU32 sadCount = 0;
    NvU8  spkAlloc = 0;
    NvU8  ceaRev = 0;
    NvU32 mnl = 0;
    NvU8  rateMask = 0;
    NvU32 i;

    /* CEA-861 extension: SADs (tag 1) + speaker allocation (tag 4). */
    if (edidLen >= 256 && edid[126] >= 1 && edid[128] == 0x02)
    {
        const NvU8 *cea = &edid[128];
        NvU32 dtdOff = cea[2];
        NvU32 off = 4;
        ceaRev = cea[1];
        if (dtdOff >= 4 && dtdOff <= 127)
        {
            while (off < dtdOff)
            {
                NvU32 tag = cea[off] >> 5;
                NvU32 len = cea[off] & 0x1f;
                if (off + 1 + len > dtdOff)
                    break;
                if (tag == 1) /* audio data block */
                {
                    NvU32 n = len / 3;
                    for (i = 0; i < n && sadCount < 15; i++, sadCount++)
                    {
                        sads[sadCount * 3 + 0] = cea[off + 1 + i * 3 + 0];
                        sads[sadCount * 3 + 1] = cea[off + 1 + i * 3 + 1];
                        sads[sadCount * 3 + 2] = cea[off + 1 + i * 3 + 2];
                    }
                }
                else if (tag == 4 && len >= 1) /* speaker allocation */
                {
                    spkAlloc = cea[off + 1];
                }
                off += 1 + len;
            }
        }
    }

    if (sadCount == 0)
    {
        /* Basic-audio fallback: LPCM, 2ch, 32/44.1/48 kHz, 16/20/24-bit. */
        sads[0] = 0x09;
        sads[1] = 0x07;
        sads[2] = 0x07;
        sadCount = 1;
        if (spkAlloc == 0)
            spkAlloc = 0x01; /* FL/FR */
    }

    /* maxFreqSupported: highest sample-rate bit across all SADs (nvkms
     * GetMaxSampleRateExtBlock). Bit i-1 of byte 2 -> code i. */
    for (i = 0; i < sadCount; i++)
        if ((sads[i * 3 + 1] & 0x7f) > rateMask)
            rateMask = sads[i * 3 + 1] & 0x7f;
    *pMaxFreq = NV0073_CTRL_DFP_ELD_AUDIO_CAPS_MAX_FREQ_SUPPORTED_0480KHZ;
    for (i = 7; i >= 1; i--)
    {
        if (rateMask & (1u << (i - 1)))
        {
            *pMaxFreq = i;
            break;
        }
    }

    /* Monitor name descriptor (type 0xFC): the raw 13-byte payload is
     * already 0x0A-terminated and 0x20-padded, exactly the ELD form. */
    {
        static const NvU32 descOff[4] = { 54, 72, 90, 108 };
        for (i = 0; i < 4 && edidLen >= 128; i++)
        {
            const NvU8 *d = &edid[descOff[i]];
            if (d[0] == 0 && d[1] == 0 && d[2] == 0 && d[3] == 0xFC)
            {
                NvU32 b;
                for (b = 0; b < 13; b++)
                    eld[20 + b] = d[5 + b];
                mnl = 13;
                break;
            }
        }
    }

    eld[0] = 2 << 3;                       /* ELD version 2 */
    eld[4] = (NvU8)((ceaRev << 5) | mnl);  /* CEA_EDID_Ver | MNL */
    eld[5] = (NvU8)((sadCount << 4) | ((isDp ? 1 : 0) << 2));
    eld[6] = 0;                            /* Aud_Synch_delay */
    eld[7] = spkAlloc;
    eld[8]  = (NvU8)(displayId & 0xff);    /* "port id" = displayId */
    eld[9]  = (NvU8)((displayId >> 8) & 0xff);
    eld[10] = (NvU8)((displayId >> 16) & 0xff);
    eld[11] = (NvU8)((displayId >> 24) & 0xff);
    eld[16] = edid[8];                     /* manufacturer */
    eld[17] = edid[9];
    eld[18] = edid[10];                    /* product code */
    eld[19] = edid[11];
    for (i = 0; i < sadCount * 3; i++)
        eld[20 + mnl + i] = sads[i];
    /* Baseline block size in DWORDs. */
    eld[2] = (NvU8)((16 + mnl + sadCount * 3 + 3) / 4);

    *pSadCount = sadCount;
}

NV_STATUS eclipse_rm_hdmi_audio(NvU32 gpuInstance, NvU32 displayMask,
                                NvU32 hdmiMask, NvBool force,
                                EclipseHdmiAudioOut *pOut)
{
    OBJGPU *pGpu;
    RM_API *pRmApi;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    GPU_MASK gpusLockedMask = 0;
    KernelDisplay *pKernelDisplay;
    NvHandle hDispClient;
    NvHandle hDispCommon;
    NvU32 rem;

    if (pOut == NULL || gpuInstance >= NV_MAX_DEVICES)
        return NV_ERR_INVALID_ARGUMENT;

    if (g_hdmiAudioDone[gpuInstance] && !force)
    {
        *pOut = g_hdmiAudioCache[gpuInstance];
        return NV_OK;
    }

    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->lastEldStatus = 0xFFFFFFFF;
    pOut->lastEnableStatus = 0xFFFFFFFF;

    if (displayMask == 0)
        return NV_ERR_INVALID_ARGUMENT;
    /* Same as eclipse_rm_edid: no step-16 gate, the display controls use
     * the RM's internal DispCommon pair and only need a GSP-booted GPU. */

    /* Same lock/visibility context as eclipse_rm_edid (which has run by
     * the time our caller invokes this — the DispCommon handles exist). */
    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuGroupLockAcquire(pGpu->gpuInstance, GPU_LOCK_GRP_ALL,
                                   GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT,
                                   &gpusLockedMask);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pRmApi = rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL);

    pKernelDisplay = GPU_GET_KERNEL_DISPLAY(pGpu);
    if (pKernelDisplay == NULL)
    {
        status = NV_ERR_NOT_SUPPORTED; /* headless GPU */
        goto unlock;
    }
    hDispClient = kdispGetInternalClientHandle(pKernelDisplay);
    hDispCommon = kdispGetDispCommonHandle(pKernelDisplay);
    if (hDispClient == 0 || hDispCommon == 0)
    {
        status = NV_ERR_INVALID_STATE; /* eclipse_rm_edid not run yet */
        goto unlock;
    }

    rem = displayMask;
    while (rem != 0)
    {
        NvU32 did = rem & (0U - rem);
        NvBool isHdmi = (hdmiMask & did) != 0;
        NV0073_CTRL_SPECIFIC_GET_EDID_V2_PARAMS *ep;
        rem &= rem - 1;

        pOut->attemptedMask |= did;

        /* nvkms HdmiSendEnable: turn on the HDMI audio engine before ELD. */
        if (isHdmi)
        {
            NV0073_CTRL_SPECIFIC_SET_HDMI_ENABLE_PARAMS he;
            NV_STATUS hst;
            portMemSet(&he, 0, sizeof(he));
            he.displayId = did;
            he.enable = NV0073_CTRL_SPECIFIC_SET_HDMI_ENABLE_TRUE;
            hst = pRmApi->Control(pRmApi, hDispClient, hDispCommon,
                                  NV0073_CTRL_CMD_SPECIFIC_SET_HDMI_ENABLE,
                                  &he, sizeof(he));
            nv_printf(0, "[eclipse-rm-trace] hdmi-audio: SET_HDMI_ENABLE id=0x%x -> 0x%x\n",
                      did, hst);
        }

        ep = portMemAllocNonPaged(sizeof(*ep));
        if (ep == NULL)
            continue;
        portMemSet(ep, 0, sizeof(*ep));
        ep->displayId  = did;
        ep->bufferSize = NV0073_CTRL_SPECIFIC_GET_EDID_MAX_EDID_BYTES;
        if (pRmApi->Control(pRmApi, hDispClient, hDispCommon,
                            NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2,
                            ep, sizeof(*ep)) == NV_OK &&
            ep->bufferSize >= 128)
        {
            NV0073_CTRL_DFP_SET_ELD_AUDIO_CAP_PARAMS ec;
            NV0073_CTRL_DFP_SET_AUDIO_ENABLE_PARAMS  ae;
            NV_STATUS st;

            portMemSet(&ec, 0, sizeof(ec));
            ec.displayId = did;
            eclipse_build_eld(ep->edidBuffer, ep->bufferSize, did,
                              !isHdmi /* isDp: non-TMDS treated as DP */,
                              ec.bufferELD, &pOut->maxFreq, &pOut->sadCount);
            ec.numELDSize = NV0073_CTRL_DFP_ELD_AUDIO_CAPS_ELD_BUFFER;
            ec.maxFreqSupported = pOut->maxFreq;
            ec.deviceEntry = NV0073_CTRL_DFP_ELD_AUDIO_CAPS_DEVICE_ENTRY_0;
            ec.ctrl = DRF_DEF(0073_CTRL, _DFP_ELD_AUDIO_CAPS_CTRL, _PD, _TRUE) |
                      DRF_DEF(0073_CTRL, _DFP_ELD_AUDIO_CAPS_CTRL, _ELDV, _TRUE);
            st = pRmApi->Control(pRmApi, hDispClient, hDispCommon,
                                 NV0073_CTRL_CMD_DFP_SET_ELD_AUDIO_CAPS,
                                 &ec, sizeof(ec));
            pOut->lastEldStatus = st;
            if (st == NV_OK)
                pOut->eldOkMask |= did;
            nv_printf(0, "[eclipse-rm-trace] hdmi-audio: SET_ELD id=0x%x -> 0x%x (sads=%u maxFreq=%u hdmi=%u)\n",
                      did, st, pOut->sadCount, pOut->maxFreq, isHdmi);

            portMemSet(&ae, 0, sizeof(ae));
            ae.displayId = did;
            ae.enable = NV_TRUE;
            st = pRmApi->Control(pRmApi, hDispClient, hDispCommon,
                                 NV0073_CTRL_CMD_DFP_SET_AUDIO_ENABLE,
                                 &ae, sizeof(ae));
            pOut->lastEnableStatus = st;
            if (st == NV_OK)
                pOut->enableOkMask |= did;
            nv_printf(0, "[eclipse-rm-trace] hdmi-audio: SET_AUDIO_ENABLE id=0x%x -> 0x%x\n",
                      did, st);

            if (isHdmi)
            {
                NV0073_CTRL_CMD_SPECIFIC_SET_HDMI_AUDIO_MUTESTREAM_PARAMS hm;
                NV0073_CTRL_SPECIFIC_SET_OD_PACKET_PARAMS op;

                portMemSet(&hm, 0, sizeof(hm));
                hm.displayId = did;
                hm.mute = NV0073_CTRL_SPECIFIC_SET_HDMI_AUDIO_MUTESTREAM_FALSE;
                st = pRmApi->Control(pRmApi, hDispClient, hDispCommon,
                                     NV0073_CTRL_CMD_SPECIFIC_SET_HDMI_AUDIO_MUTESTREAM,
                                     &hm, sizeof(hm));
                nv_printf(0, "[eclipse-rm-trace] hdmi-audio: SET_HDMI_AUDIO_MUTESTREAM unmute id=0x%x -> 0x%x\n",
                          did, st);

                /* GCP audio/video un-mute (nvkms EnableHdmiAudio). */
                portMemSet(&op, 0, sizeof(op));
                op.displayId = did;
                op.transmitControl =
                    DRF_DEF(0073_CTRL_SPECIFIC, _SET_OD_PACKET_TRANSMIT_CONTROL, _ENABLE, _YES) |
                    DRF_DEF(0073_CTRL_SPECIFIC, _SET_OD_PACKET_TRANSMIT_CONTROL, _OTHER_FRAME, _DISABLE) |
                    DRF_DEF(0073_CTRL_SPECIFIC, _SET_OD_PACKET_TRANSMIT_CONTROL, _SINGLE_FRAME, _DISABLE) |
                    DRF_DEF(0073_CTRL_SPECIFIC, _SET_OD_PACKET_TRANSMIT_CONTROL, _ON_HBLANK, _DISABLE) |
                    DRF_DEF(0073_CTRL_SPECIFIC, _SET_OD_PACKET_TRANSMIT_CONTROL, _VIDEO_FMT, _SW_CONTROLLED) |
                    DRF_DEF(0073_CTRL_SPECIFIC, _SET_OD_PACKET_TRANSMIT_CONTROL, _RESERVED_LEGACY_MODE, _NO);
                op.packetSize = 10;
                op.aPacket[0] = 0x03; /* pktType_GeneralControl */
                op.aPacket[3] = 0x10; /* HDMI_GENCTRL_PACKET_MUTE_DISABLE */
                st = pRmApi->Control(pRmApi, hDispClient, hDispCommon,
                                     NV0073_CTRL_CMD_SPECIFIC_SET_OD_PACKET,
                                     &op, sizeof(op));
                if (st == NV_OK)
                    pOut->gcpOkMask |= did;
                nv_printf(0, "[eclipse-rm-trace] hdmi-audio: GCP unmute id=0x%x -> 0x%x\n",
                          did, st);
            }
            else
            {
                NV0073_CTRL_DP_SET_AUDIO_MUTESTREAM_PARAMS dm;
                portMemSet(&dm, 0, sizeof(dm));
                dm.displayId = did;
                dm.mute = NV0073_CTRL_DP_AUDIO_MUTESTREAM_MUTE_DISABLE;
                st = pRmApi->Control(pRmApi, hDispClient, hDispCommon,
                                     NV0073_CTRL_CMD_DP_SET_AUDIO_MUTESTREAM,
                                     &dm, sizeof(dm));
                nv_printf(0, "[eclipse-rm-trace] hdmi-audio: DP_SET_AUDIO_MUTESTREAM unmute id=0x%x -> 0x%x\n",
                          did, st);
            }
        }
        else
        {
            nv_printf(0, "[eclipse-rm-trace] hdmi-audio: GET_EDID id=0x%x failed — skipping ELD\n", did);
        }
        portMemFree(ep);
    }
    status = NV_OK;

unlock:
    rmGpuGroupLockRelease(gpusLockedMask, GPUS_LOCK_FLAGS_NONE);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);

    /* Cache only a run that actually pushed an ELD, so transient early
     * states (RM not ready) retry on the next call. */
    if (status == NV_OK && pOut->eldOkMask != 0)
    {
        g_hdmiAudioCache[gpuInstance] = *pOut;
        g_hdmiAudioDone[gpuInstance]  = NV_TRUE;
    }
    return status;
}

/*
 * GEM / VM_BIND / EXEC support for the nouveau-compatible uAPI
 * (drivers/src/display/nouveau_uapi.rs, drivers/src/display/nvidia.rs
 * `nouveau_ioctl`). These generalize the FIXED, one-shot allocation/mapping/
 * submission above (step16-19: one hardcoded buffer, one hardcoded kernel)
 * into primitives an ioctl dispatcher can call repeatedly for caller-chosen
 * sizes/addresses/content.
 *
 * GEM objects here go through the REAL RM heap (NV01_MEMORY_LOCAL_USER, the
 * same class step17 uses for USERD) instead of a separate allocator carving
 * up the same physical VRAM range out-of-band -- that would double-book
 * memory RM's own heap already thinks it owns.
 *
 * None of this has run against real hardware: written in a sandbox with no
 * NVIDIA GPU. Every RM call, lock order, and struct field mirrors step16-19
 * (which DID run on real hardware, per their own comments) as closely as
 * possible; nothing here invents a new RM sequence. Test on real hardware
 * before trusting it -- see docs/README-nouveau-uapi.md.
 */

typedef struct EclipseGemAlloc
{
    NvU32 allocStatus;
    NvU32 hMemory;
} EclipseGemAlloc;

/* `bSysmem`: allocate host system memory (the nouveau GART domain) instead of
 * VRAM. NVK asks for either -- `nvkmd_nouveau_alloc_tiled_mem` picks ONE:
 *
 *     if (flags & NVKMD_MEM_GART)      domains |= NOUVEAU_WS_BO_GART;
 *     else if (flags & NVKMD_MEM_VRAM) domains |= NOUVEAU_WS_BO_VRAM;
 *
 * so a GART request carries no VRAM bit at all. Refusing those made
 * `nouveau_ws_bo_new_tiled` return NULL and `vkCreateDevice` fail with
 * VK_ERROR_OUT_OF_DEVICE_MEMORY as soon as VM_BIND started working and NVK
 * got far enough to want host memory.
 *
 * The sysmem parameters mirror step17's pushbuffer allocation, which is the
 * one sysmem path already proven on this hardware, plus _PHYSICALITY_
 * _CONTIGUOUS: `gem_map_cpu` hands userspace ONE physical address for the
 * whole object, and that is only true of a contiguous allocation. Without it
 * a scattered buffer would resolve to its first page and userspace writes
 * past 4 KiB would land on unrelated memory. */
/* The GEM object is allocated under the client of the context that asked for
 * it (ctxIdx), not under the shared ladder client.
 *
 * nvidia-smi's per-process FB column walks that client's own resources and
 * keeps only the ones whose Memory->pDevice is that client's device
 * (gpu_rmapi.c `_gpuCollectMemInfo`, the `RES_GET_HANDLE(pMemory->pDevice) ==
 * hDevice` test). Allocating every buffer under the shared ladder client made
 * that test fail for every process: labwc and Xwayland appeared in the table
 * -- they hold channels on their own client since the per-process client
 * landed -- and both reported 0 MiB, because none of the memory was theirs.
 *
 * Duping into the context's client is NOT enough: a dup shares the Memory
 * resource, so pMemory->pDevice stays the ladder's device and the same test
 * still rejects it. The owner has to be the allocating client from the start,
 * which is why the whole lifetime below takes ctxIdx. */
/* `bSysmem` is a set of flags, of which 1 (ECLIPSE_GEM_ALLOC_SYSMEM) is the
 * old boolean; 2 asks for contiguous VRAM. */
#define ECLIPSE_GEM_ALLOC_SYSMEM          1U
#define ECLIPSE_GEM_ALLOC_VRAM_CONTIGUOUS 2U
NV_STATUS eclipse_rm_gem_alloc(NvU32 gpuInstance, NvU32 ctxIdx, NvU64 size, NvU32 bSysmem,
                               EclipseGemAlloc *pOut)
{
    NvU32 hOwnerClient = 0;
    NvU32 hOwnerDevice = 0;
    OBJGPU *pGpu;
    RM_API *pRmApi;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    /* VRAM and sysmem take the RM's locks differently -- see the long note
     * at the acquire below. */
    const NvBool bVidmem = ((bSysmem & ECLIPSE_GEM_ALLOC_SYSMEM) == 0);
    NvBool bGpuLocked = NV_FALSE;

    if (pOut == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->allocStatus = 0xFFFFFFFF;

    if (!g_grAllocDone[gpuInstance])
    {
        return NV_ERR_INVALID_STATE; /* need hClient/hDevice from step16 */
    }

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    /* The GPU lock, and ONLY for the sysmem path.
     *
     * Sysmem (NV01_MEMORY_SYSTEM): RMAPI_GPU_LOCK_INTERNAL (rmapi.c:
     * bGpuLockInternal=NV_TRUE) assumes the caller already owns the GPU
     * device lock and acquires neither the API nor the GPU lock itself.
     * With only the API lock held, rmDeviceGpuLockIsOwner() is false, so any
     * control RPC to GSP trips the rpc.c:9834 assert and RM then performs a
     * mid-RPC SAFE_LOCK_UPGRADE -- acquiring the GPU lock out of order
     * against the kernel VMAR spinlock, which deadlocks under SMP. Take the
     * GPU lock up front (as eclipse_rm_exec_submit does) so the order is
     * always API lock -> GPU lock -> VMAR.
     *
     * VRAM (NV01_MEMORY_LOCAL_USER) is the opposite, and the RM says so
     * itself. vidmemAllocResources allocates from PMA FIRST and only then
     * takes the device GPU lock (video_mem.c:699), with the comment "Can't
     * move locking up as PMA locks need to be taken first. Acquire the lock
     * *only after* PMA is done allocating." If the lock is ALREADY held it
     * takes the other branch and asserts:
     *
     *     Assertion failed: 0 @ video_mem.c:705
     *
     * which is what Moebius' dmesg of 27-dic is full of -- one of those per
     * VRAM GEM_NEW that NVK makes. Holding it meant PMA ran under the GPU
     * lock, the reverse of the order the RM states, so the recovery PMA
     * leans on when VRAM is tight (scrub-wait, eviction, both of which
     * deschedule and need other RM work to make progress) ran with every
     * other RM user shut out. A card that still had free-but-unscrubbed
     * pages then answered NV_ERR_NO_MEMORY, which Mesa turns into
     * VK_ERROR_OUT_OF_DEVICE_MEMORY and wgpu prints as «Not enough memory
     * left.» -- on a card with gigabytes free.
     *
     * So for VRAM, do what Linux's own userspace path does
     * (rmapiAllocWithSecInfo through RMAPI_EXTERNAL): hold the API lock and
     * let the RM take the GPU lock where it means to. The interface for
     * "the caller holds the API lock, you take the GPU lock" is
     * RMAPI_API_LOCK_INTERNAL (bApiLockInternal=NV_TRUE,
     * bGpuLockInternal=NV_FALSE, rmapi.c:117). */
    if (!bVidmem)
    {
        status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
        if (status != NV_OK)
        {
            rmapiLockRelease();
            gpumgrThreadDisableExpandedGpuVisibility();
            threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
            return status;
        }
        bGpuLocked = NV_TRUE;
    }

    pRmApi = rmapiGetInterface(bVidmem ? RMAPI_API_LOCK_INTERNAL
                                       : RMAPI_GPU_LOCK_INTERNAL);
    _eclipse_rm_ctx_handles(gpuInstance, ctxIdx, &hOwnerClient, &hOwnerDevice);
    status = serverGetClientUnderLock(&g_resServ, hOwnerClient, &pRsClient);
    if (status != NV_OK)
    {
        goto unlock;
    }

    {
        NV_MEMORY_ALLOCATION_PARAMS params;
        portMemSet(&params, 0, sizeof(params));
        params.owner = HEAP_OWNER_RM_CLIENT_GENERIC;
        params.type = NVOS32_TYPE_IMAGE;
        params.size = size;
        /* Sysmem/GART: ask for COHERENCY_CACHED so GPU DMA snoops the host
         * caches (same attr as the hwcursor path below). Without it, No-Snoop
         * TLPs left mild static on client dmabufs (Firefox GPU WebRender)
         * that a CPU-written software path never showed. VRAM stays VIDMEM. */
        params.attr = (bSysmem & ECLIPSE_GEM_ALLOC_SYSMEM)
            ? (DRF_DEF(OS32, _ATTR, _LOCATION, _PCI) |
               DRF_DEF(OS32, _ATTR, _PHYSICALITY, _CONTIGUOUS) |
               DRF_DEF(OS32, _ATTR, _COHERENCY, _CACHED))
            : DRF_DEF(OS32, _ATTR, _LOCATION, _VIDMEM);
        /* A VRAM object the CPU will map through BAR1 and the display may
         * scan out (eclipse_rm_gem_map_bar1): one run of VRAM, so that one
         * VRAM offset describes all of it for the display's context DMA and
         * for a pitched copy-engine read. */
        if (bSysmem == ECLIPSE_GEM_ALLOC_VRAM_CONTIGUOUS)
            params.attr |= DRF_DEF(OS32, _ATTR, _PHYSICALITY, _CONTIGUOUS);
        params.attr2 = NVOS32_ATTR2_NONE;
        status = clientGenResourceHandle(pRsClient, &pOut->hMemory);
        if (status != NV_OK) goto unlock;
        pOut->allocStatus = pRmApi->AllocWithHandle(pRmApi, hOwnerClient,
                                                    hOwnerDevice, pOut->hMemory,
                                                    (bSysmem & ECLIPSE_GEM_ALLOC_SYSMEM)
                                                        ? NV01_MEMORY_SYSTEM
                                                        : NV01_MEMORY_LOCAL_USER,
                                                    &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] gem_alloc(%s): %llu B -> 0x%x hMemory=0x%x ctx%u client=0x%x\n",
                  (bSysmem & ECLIPSE_GEM_ALLOC_SYSMEM) ? "sysmem/GART" :
                  (bSysmem == ECLIPSE_GEM_ALLOC_VRAM_CONTIGUOUS) ? "vidmem/VRAM contiguous" :
                  "vidmem/VRAM",
                  size, pOut->allocStatus, pOut->hMemory, ctxIdx, hOwnerClient);
    }
    status = NV_OK; /* per-stage status carries the failure */

unlock:
    if (bGpuLocked)
    {
        rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    }
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * How much of this GPU's framebuffer heap the RM itself says is free, in KiB.
 *
 * This exists for ONE caller: the line a refused VRAM GEM_NEW leaves in the
 * dmesg. «Not enough memory left.» is what Mesa and wgpu print for a whole
 * family of unrelated refusals, so a person reading it cannot tell a card
 * that is genuinely full from a ceiling somewhere in this port. The RM's own
 * HEAP_FREE, next to the size that was asked for, is the whole difference.
 *
 * Read-only: NV2080_CTRL_CMD_FB_GET_INFO_V2, the same control step-8 runs,
 * with the same locks (the RPC to GSP asserts rmDeviceGpuLockIsOwner).
 * Answers NV_ERR_* and leaves the outputs alone if the GPU is not up.
 */
NV_STATUS eclipse_rm_fb_heap(NvU32 gpuInstance, NvU32 *pTotalKb, NvU32 *pFreeKb)
{
    OBJGPU *pGpu;
    RM_API *pRmApi;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    GPU_MASK gpusLockedMask = 0;
    NV2080_CTRL_FB_GET_INFO_V2_PARAMS fbParams;

    if (pTotalKb == NULL || pFreeKb == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    *pTotalKb = 0;
    *pFreeKb = 0;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized || pGpu->hInternalClient == 0)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuGroupLockAcquire(pGpu->gpuInstance, GPU_LOCK_GRP_SUBDEVICE,
                                   GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT,
                                   &gpusLockedMask);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pRmApi = GPU_GET_PHYSICAL_RMAPI(pGpu);
    portMemSet(&fbParams, 0, sizeof(fbParams));
    fbParams.fbInfoListSize = 2;
    fbParams.fbInfoList[0].index = NV2080_CTRL_FB_INFO_INDEX_HEAP_SIZE;
    fbParams.fbInfoList[1].index = NV2080_CTRL_FB_INFO_INDEX_HEAP_FREE;
    status = pRmApi->Control(pRmApi, pGpu->hInternalClient,
                             pGpu->hInternalSubdevice,
                             NV2080_CTRL_CMD_FB_GET_INFO_V2,
                             &fbParams, sizeof(fbParams));
    if (status == NV_OK)
    {
        *pTotalKb = fbParams.fbInfoList[0].data;
        *pFreeKb = fbParams.fbInfoList[1].data;
    }

    rmGpuGroupLockRelease(gpusLockedMask, GPUS_LOCK_FLAGS_NONE);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/* Frees through the client that owns the object -- see eclipse_rm_gem_alloc.
 * Freeing through the shared ladder client would not find the handle at all
 * once the object belongs to a per-process client. */
NV_STATUS eclipse_rm_gem_free(NvU32 gpuInstance, NvU32 ctxIdx, NvU32 hMemory)
{
    NvU32 hOwnerClient = 0;
    NvU32 hOwnerDevice = 0;
    OBJGPU *pGpu;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;

    if (!g_grAllocDone[gpuInstance] || hMemory == 0)
    {
        return NV_ERR_INVALID_STATE;
    }
    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return NV_ERR_INVALID_ARGUMENT;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    /* Own the GPU device lock across the RMAPI_GPU_LOCK_INTERNAL call below;
     * see eclipse_rm_gem_alloc for why (rpc.c:9834 / SMP VMAR deadlock). */
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    {
        RM_API *pRmApi = rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL);
        _eclipse_rm_ctx_handles(gpuInstance, ctxIdx, &hOwnerClient, &hOwnerDevice);
        (void) hOwnerDevice;
        /* Its BAR1 mapping first, while the memory it points at is still
         * this object's (see g_gemBar1). */
        _eclipse_gem_bar1_release(pGpu, gpuInstance, hOwnerClient, hMemory);
        status = pRmApi->Free(pRmApi, hOwnerClient, hMemory);
        nv_printf(0, "[eclipse-rm-trace] gem_free: hMemory=0x%x -> 0x%x\n", hMemory, status);
    }

    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

typedef struct EclipseGemMapCpu
{
    NvU32 lookupStatus;
    /* NV0041_CTRL_CMD_GET_SURFACE_PHYS_ATTR_APERTURE_VIDMEM (0) when this is
     * meaningful; anything else (e.g. sysmem) means physAddr was NOT filled
     * in and must not be treated as a BAR1-relative offset. */
    NvU32 addressSpace;
    NvU64 physAddr;
    NvU64 size;
} EclipseGemMapCpu;

/*
 * Resolve a GEM_NEW-allocated hMemory to the physical offset a CPU can use
 * to reach it through the console GPU's BAR1 aperture -- the same
 * fb_phys/bar1_phys arithmetic step18's ce_fill_fb/ce_blit already rely on
 * (see bringup_ce_fill_fb's comment), just for an arbitrary vidmem
 * allocation instead of the boot framebuffer.
 *
 * This is a pure RM bookkeeping query -- no BAR aperture is touched, no
 * hardware register is read, nothing can hang. memGetByHandle + pMemDesc
 * mirrors step18's OWN "locate the live objects behind a handle" lookup
 * (memGetByHandle(pRsClient, g_grChanCache[gpuInstance].hPhysBuf, &pBufMemory) ->
 * pBufMemory->pMemDesc above); memdescGetPhysAddr(..., AT_CPU, 0) is the
 * same call RM's own mem_desc.c uses internally to turn an ADDR_FBMEM
 * memdesc into a CPU-side aperture-relative offset (see e.g.
 * kbusMapCoherentCpuMapping_GH100's "bar1PhysAddr = ...FbBase + fbOffset"
 * pattern, where fbOffset comes from exactly this call with AT_CPU).
 *
 * NOT used: NV0041_CTRL_CMD_GET_SURFACE_PHYS_ATTR -- its own header says
 * "This call is only currently supported in the MODS environment", i.e. it
 * would silently NV_ERR_NOT_SUPPORTED on a real production RM build. The
 * internal memdescGetPhysAddr() this function uses instead has no such
 * caveat and is called this same way throughout RM's own kernel code.
 */
/* Resolves the object through its owning client -- see eclipse_rm_gem_alloc. */
NV_STATUS eclipse_rm_gem_map_cpu(NvU32 gpuInstance, NvU32 ctxIdx, NvU32 hMemory,
                                 EclipseGemMapCpu *pOut)
{
    NvU32 hOwnerClient = 0;
    NvU32 hOwnerDevice = 0;
    OBJGPU *pGpu;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    Memory *pMemory = NULL;
    MEMORY_DESCRIPTOR *pMemDesc = NULL;

    if (pOut == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->lookupStatus = 0xFFFFFFFF;

    if (!g_grAllocDone[gpuInstance] || hMemory == 0)
    {
        return NV_ERR_INVALID_STATE; /* need hClient from step16 */
    }

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return NV_ERR_INVALID_ARGUMENT;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    _eclipse_rm_ctx_handles(gpuInstance, ctxIdx, &hOwnerClient, &hOwnerDevice);
    (void) hOwnerDevice;
    status = serverGetClientUnderLock(&g_resServ, hOwnerClient, &pRsClient);
    if (status == NV_OK)
        status = memGetByHandle(pRsClient, hMemory, &pMemory);
    if (status == NV_OK)
    {
        pMemDesc = pMemory->pMemDesc;
        if (pMemDesc == NULL)
            status = NV_ERR_INVALID_STATE;
    }
    pOut->lookupStatus = status;
    nv_printf(0, "[eclipse-rm-trace] gem_map_cpu: hMemory=0x%x lookup -> 0x%x\n",
              hMemory, pOut->lookupStatus);

    if (status == NV_OK)
    {
        pOut->addressSpace = memdescGetAddressSpace(pMemDesc);
        if (pOut->addressSpace == ADDR_FBMEM)
        {
            /* NEVER publish a "CPU physical address" for VRAM.
             *
             * memdescGetPhysAddr(AT_CPU) on an FBMEM memdesc returns the
             * offset WITHIN VIDEO MEMORY (e.g. 0x200000), not an address on
             * the host bus: VRAM is only CPU-reachable through a BAR1
             * aperture mapping, which nothing here creates. Publishing that
             * offset let userspace mmap host RAM at 2 MB -- kernel code and
             * data -- and the first frame the compositor rendered into its
             * "VRAM" swapchain smashed the kernel from below (observed on
             * real hardware as a VMAR-teardown spinlock deadlock,
             * zircon-object/src/vm/vmar.rs, once the swapchain allocation
             * finally succeeded). VRAM objects are simply not CPU-mappable
             * until a real BAR1 mapping path exists: report NOT_SUPPORTED
             * and let GEM_NEW hand out map_handle=0, which is honest. */
            nv_printf(0, "[eclipse-rm-trace] gem_map_cpu: hMemory=0x%x is FBMEM -- VRAM has no "
                         "CPU address without a BAR1 mapping; not CPU-mappable\n", hMemory);
            pOut->lookupStatus = NV_ERR_NOT_SUPPORTED;
        }
        else if (pOut->addressSpace != ADDR_SYSMEM)
        {
            /* Not one of ours -- refuse rather than hand back a physAddr
             * whose meaning we do not know. */
            pOut->lookupStatus = NV_ERR_NOT_SUPPORTED;
        }
        else if (pOut->addressSpace == ADDR_SYSMEM &&
                 !memdescGetContiguity(pMemDesc, AT_CPU))
        {
            /* The caller maps ONE physical range for the whole object. A
             * scattered sysmem allocation would resolve to its first page
             * only, and every userspace write past 4 KiB would land on
             * unrelated memory -- refuse instead. `gem_alloc` asks for
             * _PHYSICALITY_CONTIGUOUS precisely so this never fires. */
            nv_printf(0, "[eclipse-rm-trace] gem_map_cpu: hMemory=0x%x is SYSMEM but NOT "
                         "contiguous -- refusing to publish a single physAddr\n", hMemory);
            pOut->lookupStatus = NV_ERR_NOT_SUPPORTED;
        }
        else
        {
            pOut->physAddr = memdescGetPhysAddr(pMemDesc, AT_CPU, 0);
            pOut->size = pMemDesc->Size;
        }
    }

    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return NV_OK; /* per-stage status (pOut->lookupStatus) carries the failure */
}

typedef struct EclipseGemBar1
{
    NvU32 status;      /* NV_OK: hostPa maps the whole object */
    NvU32 bPhysical;   /* BAR1 in physical mode (no VA was allocated) */
    NvU64 bar1Offset;  /* where in BAR1 the object starts */
    NvU64 length;      /* bytes mapped: the object's size */
    NvU64 hostPa;      /* the CPU's address for byte 0 of the object */
    NvU64 vramOffset;  /* the object's VRAM offset (AT_GPU) */
} EclipseGemBar1;

/*
 * Map a VRAM GEM object into BAR1 for the CPU, as RmMapMemory does for an
 * FBMEM object (rmapi/mapping_cpu.c: kbusMapFbAperture_HAL with
 * BUS_MAP_FB_FLAGS_MAP_UNICAST), and hand back the host physical address of
 * the mapping: BAR1's base plus the VA the RM picked. That address is what
 * GEM_NEW publishes for mmap and PRIME; it is the VRAM itself, seen through
 * the aperture, which is how nouveau and nvidia-drm map a buffer that lives
 * in VRAM.
 *
 * This is the path eclipse_rm_gem_map_cpu refuses to fake: there an FBMEM
 * object's VRAM offset was once published as if it were a host address, and
 * userspace painted over low kernel RAM. Here the address is a real BAR1
 * mapping, made by the RM and given back by eclipse_rm_gem_free.
 *
 * Only for a contiguous object (ECLIPSE_GEM_ALLOC_VRAM_CONTIGUOUS), so that
 * vramOffset describes all of it. `maxBytes` caps what all of this GPU's
 * mappings may hold together, leaving the rest of BAR1 to the RM (the
 * console, USERD, the RM's own transfers): over it this returns
 * NV_ERR_NO_MEMORY in pOut->status and the caller puts the object in host
 * memory instead.
 */
NV_STATUS eclipse_rm_gem_map_bar1(NvU32 gpuInstance, NvU32 ctxIdx, NvU32 hMemory,
                                  NvU64 maxBytes, EclipseGemBar1 *pOut)
{
    NvU32 hOwnerClient = 0;
    NvU32 hOwnerDevice = 0;
    OBJGPU *pGpu;
    KernelBus *pKernelBus;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    Memory *pMemory = NULL;
    MEMORY_DESCRIPTOR *pMemDesc = NULL;
    EclipseGemBar1Slot *pSlot = NULL;
    NvU64 size = 0;
    NvU32 i;

    if (pOut == NULL)
        return NV_ERR_INVALID_ARGUMENT;
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->status = NV_ERR_GENERIC;
    if (gpuInstance >= ECLIPSE_MAX_GPUS || !g_grAllocDone[gpuInstance] || hMemory == 0)
        return NV_ERR_INVALID_STATE;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized || !pGpu->bStateLoaded)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    /* kbusMapFbAperture asserts the GPU lock (it writes BAR1 PTEs); API lock
     * first, then the GPU lock, as everywhere else. */
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pKernelBus = GPU_GET_KERNEL_BUS(pGpu);
    _eclipse_rm_ctx_handles(gpuInstance, ctxIdx, &hOwnerClient, &hOwnerDevice);
    (void) hOwnerDevice;
    status = serverGetClientUnderLock(&g_resServ, hOwnerClient, &pRsClient);
    if (status == NV_OK)
        status = memGetByHandle(pRsClient, hMemory, &pMemory);
    if (status == NV_OK && (pMemory->pMemDesc == NULL || pKernelBus == NULL))
        status = NV_ERR_INVALID_STATE;
    if (status != NV_OK)
        goto done;

    pMemDesc = memdescGetMemDescFromGpu(pMemory->pMemDesc, pGpu);
    size = memdescGetSize(pMemDesc);
    if (memdescGetAddressSpace(pMemDesc) != ADDR_FBMEM ||
        !memdescGetContiguity(pMemDesc, AT_GPU) || size == 0)
    {
        status = NV_ERR_NOT_SUPPORTED;
        goto done;
    }
    if (g_gemBar1Bytes[gpuInstance] + size > maxBytes)
    {
        status = NV_ERR_NO_MEMORY;
        goto done;
    }
    for (i = 0; i < ECLIPSE_GEM_BAR1_SLOTS && pSlot == NULL; i++)
    {
        if (g_gemBar1[i].hMemory == 0)
            pSlot = &g_gemBar1[i];
    }
    if (pSlot == NULL)
    {
        status = NV_ERR_INSUFFICIENT_RESOURCES;
        goto done;
    }

    pOut->vramOffset = memdescGetPhysAddr(pMemDesc, AT_GPU, 0);
    if (kbusIsBar1PhysicalModeEnabled(pKernelBus))
    {
        /* BAR1 maps VRAM one to one: nothing to allocate or give back. */
        pOut->bPhysical = NV_TRUE;
        pOut->bar1Offset = pOut->vramOffset;
        pOut->length = size;
    }
    else
    {
        NvU64 aperOffset = 0;
        NvU64 length = size;

        status = kbusMapFbApertureSingle(pGpu, pKernelBus, pMemDesc, 0, &aperOffset, &length,
                                         BUS_MAP_FB_FLAGS_MAP_UNICAST, NULL);
        if (status != NV_OK)
            goto done;
        if (length < size)
        {
            (void) kbusUnmapFbApertureSingle(pGpu, pKernelBus, pMemDesc, aperOffset, length,
                                             BUS_MAP_FB_FLAGS_MAP_UNICAST);
            status = NV_ERR_INSUFFICIENT_RESOURCES;
            goto done;
        }
        pOut->bar1Offset = aperOffset;
        pOut->length = length;
    }
    pOut->hostPa = gpumgrGetGpuPhysFbAddr(pGpu) + pOut->bar1Offset;

    pSlot->gpuInstance = gpuInstance;
    pSlot->hClient = hOwnerClient;
    pSlot->hMemory = hMemory;
    pSlot->bPhysical = pOut->bPhysical;
    pSlot->aperOffset = pOut->bar1Offset;
    pSlot->length = pOut->length;
    pSlot->hostPa = pOut->hostPa;
    pSlot->pMemDesc = pMemDesc;
    g_gemBar1Bytes[gpuInstance] += pOut->length;

done:
    pOut->status = status;
    nv_printf(0, "[eclipse-rm-trace] gem_bar1: map hMemory=0x%x %llu B -> 0x%x BAR1 0x%llx host 0x%llx "
                 "VRAM 0x%llx (%llu B mapped on this GPU)\n",
              hMemory, size, status, pOut->bar1Offset, pOut->hostPa, pOut->vramOffset,
              g_gemBar1Bytes[gpuInstance]);
    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return NV_OK; /* pOut->status carries the failure */
}

/* Physical address of the RM-backed channel's error notifier (the 4 KiB
 * sysmem buffer step17 passes as `hObjectError`), for the CALLER to read
 * through its own memory window.
 *
 * This exists because the obvious approach -- CPU-mapping the notifier here
 * with `memmgrMemDescBeginTransfer` and dereferencing it -- faulted on real
 * hardware: the transfer surface handed back a kernel VA
 * (0xffff8010_8168_8000-shaped) that Eclipse's page tables do not back, and
 * the read took the whole kernel down with KERNEL PAGE FAULT / NOT_FOUND.
 * `memdescGetPhysAddr` is pure bookkeeping on a memdesc field -- the exact
 * recipe `eclipse_rm_gem_map_cpu` already runs on this hardware every
 * GEM_NEW -- and the notifier is a single 4 KiB page, so one PA describes
 * all of it. The caller (drivers/src/display/nvidia.rs) reads it through
 * `crate::bus::phys_to_virt`, the same window the framebuffer blit uses. */
NV_STATUS eclipse_rm_chan_notifier_pa(NvU32 gpuInstance, NvU64 *pPa)
{
    OBJGPU *pGpu;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    Memory *pMemory = NULL;

    if (pPa == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    *pPa = 0;
    if (!g_grAllocDone[gpuInstance] || !g_grChanDone[gpuInstance] || g_grChanCache[gpuInstance].hNotifier == 0)
    {
        return NV_ERR_INVALID_STATE; /* need step16+step17 */
    }

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return NV_ERR_INVALID_ARGUMENT;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    status = serverGetClientUnderLock(&g_resServ, g_grAllocCache[gpuInstance].hClient, &pRsClient);
    if (status == NV_OK)
        status = memGetByHandle(pRsClient, g_grChanCache[gpuInstance].hNotifier, &pMemory);
    if (status == NV_OK && (pMemory->pMemDesc == NULL))
        status = NV_ERR_INVALID_STATE;
    if (status == NV_OK)
        *pPa = memdescGetPhysAddr(pMemory->pMemDesc, AT_CPU, 0);

    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/* Allocate an ENGINE CLASS OBJECT on the RM-backed channel -- the missing
 * piece behind the boot-after-boot MMU fault (RC 31, engine GRAPHICS).
 *
 * The channel selftest proved the whole submission path with a host-class
 * semaphore push, yet Mesa's first push still killed the channel. Its dump
 * explained why: the very first method is SET_OBJECT(subch 0, 0xC597 =
 * TURING_A 3D). Host methods need no engine context, but the moment the 3D
 * class is used, the GR engine loads a channel context THAT WAS NEVER BUILT:
 * allocating the class object on the channel is what makes the RM/GSP create
 * the golden context image, the patch buffer and the global buffers (and map
 * them into the channel's VAS). step17 only ever allocated TURING_COMPUTE_A,
 * and our NVIF NEW for subchannel classes was bookkeeping-only. So GR
 * context load walked unmapped VAs -> MMU fault attributed to engine
 * GRAPHICS (notifier info16=1) -> robust-channel recovery -> GPGet frozen.
 *
 * Params per class family (mirrors step17's proven compute alloc):
 * - GR classes (xx97 3D, xxC0 compute, 902D 2D, A140 inline-to-memory):
 *   NV_GR_ALLOCATION_PARAMETERS { version=2, size=sizeof } zeroed otherwise.
 * - Copy classes (xxB5): NVB0B5_ALLOCATION_PARAMETERS { VERSION_1,
 *   NV2080_ENGINE_TYPE_COPY0 } (engineType as 2080 ordinal per clb0b5sw.h).
 */
NV_STATUS eclipse_rm_class_alloc(NvU32 gpuInstance, NvU32 ctxIdx, NvU32 classId,
                                 NvU32 *pHObject, NvU32 *pAllocStatus)
{
    OBJGPU *pGpu;
    RM_API *pRmApi;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    NvU32 hChannel;
    NvU32 hCtxClient = 0;
    NvU32 hCtxDevice = 0;

    if (pHObject == NULL || pAllocStatus == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    *pHObject = 0;
    *pAllocStatus = 0xFFFFFFFF;
    /* The engine class object is a child of the CHANNEL, so it must be built on
     * the SAME channel whose EXEC will submit that class's methods. The
     * compositor is ctx 0 (the step16/step17 singleton); each GL client owns a
     * ctx >= 1 with its OWN channel (eclipse_rm_ctx_alloc). Building a client's
     * 3D class on the compositor's channel (as this used to, unconditionally)
     * left the client's channel with no GR context, so NVK's first 3D method
     * (SET_OBJECT(0xC597) + a 3D method) on the CLIENT channel loaded a context
     * that was never built there -> the PBDMA hangs mid-push (GPGet one short of
     * the fence), no MMU fault, no GR exception, and NVK's fence times out. */
    if (ctxIdx >= ECLIPSE_MAX_CTX)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    if (!g_grAllocDone[gpuInstance] || !g_grChanDone[gpuInstance] || g_grChanCache[gpuInstance].hChannel == 0)
    {
        return NV_ERR_INVALID_STATE; /* need step16+step17 (shared ladder base) */
    }
    if (ctxIdx == 0)
    {
        hChannel = g_grChanCache[gpuInstance].hChannel;
    }
    else
    {
        if (!g_ctxDone[gpuInstance][ctxIdx] || g_ctxAlloc[gpuInstance][ctxIdx].hChannel == 0)
        {
            return NV_ERR_INVALID_STATE; /* client context not built yet */
        }
        hChannel = g_ctxAlloc[gpuInstance][ctxIdx].hChannel;
    }

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    /* Own the GPU device lock across the RMAPI_GPU_LOCK_INTERNAL calls below;
     * see eclipse_rm_gem_alloc for why (rpc.c:9834 / SMP VMAR deadlock). */
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pRmApi = rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL);
    /* The object is a child of the context's CHANNEL, so it is allocated in
     * the client that owns that channel -- the context's own, except for ctx0,
     * which is still the shared ladder's. This is also what makes the process
     * visible as a graphics process: GPU_GET_PIDS reports a client that owns a
     * ChannelDescendant of the queried class, and this is that object. */
    _eclipse_rm_ctx_handles(gpuInstance, ctxIdx, &hCtxClient, &hCtxDevice);
    (void)hCtxDevice;
    status = serverGetClientUnderLock(&g_resServ, hCtxClient, &pRsClient);
    if (status != NV_OK)
    {
        goto unlock;
    }
    status = clientGenResourceHandle(pRsClient, pHObject);
    if (status != NV_OK)
    {
        goto unlock;
    }

    if ((classId & 0xff) == 0xb5)
    {
        NVB0B5_ALLOCATION_PARAMETERS params;
        portMemSet(&params, 0, sizeof(params));
        params.version = NVB0B5_ALLOCATION_PARAMETERS_VERSION_1;
        params.engineType = NV2080_ENGINE_TYPE_COPY0;
        *pAllocStatus = pRmApi->AllocWithHandle(pRmApi, hCtxClient,
                                                hChannel, *pHObject,
                                                classId, &params, sizeof(params));
    }
    else
    {
        NV_GR_ALLOCATION_PARAMETERS params;
        portMemSet(&params, 0, sizeof(params));
        params.version = 2;
        params.size = sizeof(params);
        *pAllocStatus = pRmApi->AllocWithHandle(pRmApi, hCtxClient,
                                                hChannel, *pHObject,
                                                classId, &params, sizeof(params));
    }
    nv_printf(0, "[eclipse-rm-trace] class_alloc: 0x%x ctx%u on hChannel=0x%x (client 0x%x) -> 0x%x hObject=0x%x\n",
              classId, ctxIdx, hChannel, hCtxClient, *pAllocStatus, *pHObject);
    status = NV_OK; /* per-stage status carries the failure */

unlock:
    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/* Free a class object allocated by eclipse_rm_class_alloc. `ctxIdx` has to be
 * the one it was allocated for: the handle only exists in that context's
 * client, and a Free against the wrong client is at best a no-op error and at
 * worst hits an unrelated object that happens to share the number. */
NV_STATUS eclipse_rm_class_free(NvU32 gpuInstance, NvU32 ctxIdx, NvU32 hObject)
{
    OBJGPU *pGpu;
    RM_API *pRmApi;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    NvU32 hCtxClient = 0;
    NvU32 hCtxDevice = 0;

    if (!g_grAllocDone[gpuInstance] || hObject == 0 || ctxIdx >= ECLIPSE_MAX_CTX)
    {
        return NV_ERR_INVALID_STATE;
    }
    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return NV_ERR_INVALID_ARGUMENT;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    /* Own the GPU device lock across the RMAPI_GPU_LOCK_INTERNAL call below;
     * see eclipse_rm_gem_alloc for why (rpc.c:9834 / SMP VMAR deadlock). */
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pRmApi = rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL);
    _eclipse_rm_ctx_handles(gpuInstance, ctxIdx, &hCtxClient, &hCtxDevice);
    (void)hCtxDevice;
    status = pRmApi->Free(pRmApi, hCtxClient, hObject);
    nv_printf(0, "[eclipse-rm-trace] class_free: ctx%u hObject=0x%x (client 0x%x) -> 0x%x\n",
              ctxIdx, hObject, hCtxClient, status);

    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

typedef struct EclipseVmBind
{
    NvU32 virtStatus;
    NvU32 mapStatus;
    NvU32 hVirt;
    /* The context-side dup of `hMemory`, when the bind crossed clients (the
     * usual case now: the GEM object lives in the shared client, the VA space
     * in the context's own). The caller has to hand it back to
     * eclipse_rm_vm_bind_unmap, which is where it is freed. 0 when no dup was
     * needed, i.e. a ctx0 bind. */
    NvU32 hDup;
    NvU64 actualVA;
} EclipseVmBind;

/* Generalizes step17 items 3+4 (reserve a VA range in hVas, then map real
 * memory into it) for a caller-chosen handle/size/address instead of the
 * one hardcoded channel buffer. */
/* `ownerCtxIdx` is the context whose client OWNS hMemory (the one GEM_NEW ran
 * under); `ctxIdx` is the context being bound into. They are the same for a
 * process mapping its own buffer, and differ when a buffer crosses processes
 * -- an imported dma-buf, or the compositor binding a client's scanout. The
 * dup below exists for exactly that second case, and must now source from the
 * owner rather than from the shared ladder client, which no longer holds
 * anybody's GEM objects. */
NV_STATUS eclipse_rm_vm_bind_map(NvU32 gpuInstance, NvU32 ctxIdx, NvU32 ownerCtxIdx,
                                  NvU32 hMemory, NvU64 size,
                                  NvU64 requestedVA, NvU64 boOffset, NvU32 pteKind,
                                  NvU32 bHonourCompressedKind, EclipseVmBind *pOut)
{
    NvU32 hOwnerClient = 0;
    NvU32 hOwnerDevice = 0;
    OBJGPU *pGpu;
    RM_API *pRmApi;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    RsClient *pGemClient = NULL;
    /* Per-process context: ctxIdx 0 is the compositor's singleton VA space
     * (the original behavior, unchanged); ctxIdx >= 1 is a GL client's OWN VA
     * space built by eclipse_rm_ctx_alloc. The bind maps into that VAS.
     *
     * The memory object (hMemory) still lives in the SHARED client -- GEM_NEW
     * knows nothing about contexts -- while the VA space now lives in the
     * context's own, and MapDma needs all four of its handles in one client.
     * The bind therefore dups hMemory into the context's client and maps the
     * dup; a dup is a second reference to the same pages, so what the GPU
     * ends up seeing is unchanged. `pOut->hDup` carries it back out, because
     * unbinding has to free it. */
    NvU32 hVas;
    NvU32 hCtxClient = 0;
    NvU32 hCtxDevice = 0;
    NvU32 hBindMem;

    if (pOut == NULL || ctxIdx >= ECLIPSE_MAX_CTX)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->virtStatus = 0xFFFFFFFF;
    pOut->mapStatus  = 0xFFFFFFFF;

    if ((ctxIdx == 0 && !g_grAllocDone[gpuInstance]) || (ctxIdx != 0 && !g_ctxDone[gpuInstance][ctxIdx]))
    {
        return NV_ERR_INVALID_STATE; /* need the (per-ctx) VAS allocated first */
    }
    hVas = (ctxIdx == 0) ? g_grAllocCache[gpuInstance].hVas : g_ctxAlloc[gpuInstance][ctxIdx].hVas;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    /* Own the GPU device lock across the RMAPI_GPU_LOCK_INTERNAL calls below;
     * see eclipse_rm_gem_alloc for why (rpc.c:9834 / SMP VMAR deadlock). This
     * is the path whose Map/Alloc touch the kernel VMAR, so a consistent
     * GPU-lock-before-VMAR order here is what actually breaks the deadlock. */
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pRmApi = rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL);
    _eclipse_rm_ctx_handles(gpuInstance, ctxIdx, &hCtxClient, &hCtxDevice);
    status = serverGetClientUnderLock(&g_resServ, hCtxClient, &pRsClient);
    if (status != NV_OK)
    {
        goto unlock;
    }
    /* The GEM object's own client, for the memdesc lookup further down: the
     * PTE kind is set on the memory DESCRIPTOR, which the dup shares, so it
     * can be read and written through either handle. Going through the
     * original keeps that step independent of whether a dup was needed --
     * and the original is now the OWNER's client, not the ladder's. Looking
     * it up in the ladder client would silently find nothing and drop the
     * tile kind back to the default, which is a corrupted surface, not an
     * error. */
    _eclipse_rm_ctx_handles(gpuInstance, ownerCtxIdx, &hOwnerClient, &hOwnerDevice);
    (void) hOwnerDevice;
    status = serverGetClientUnderLock(&g_resServ, hOwnerClient, &pGemClient);
    if (status != NV_OK)
    {
        goto unlock;
    }

    hBindMem = hMemory;
    if (hCtxClient != hOwnerClient)
    {
        pOut->hDup = 0; /* 0 = let the destination client assign the handle */
        status = pRmApi->DupObject(pRmApi, hCtxClient, hCtxDevice, &pOut->hDup,
                                   hOwnerClient, hMemory,
                                   NV04_DUP_HANDLE_FLAGS_NONE);
        if (status != NV_OK)
        {
            nv_printf(0, "[eclipse-rm-trace] vm_bind_map: dup hMemory=0x%x into ctx%u "
                         "client 0x%x -> 0x%x\n", hMemory, ctxIdx, hCtxClient, status);
            pOut->hDup = 0;
            pOut->virtStatus = status;
            status = NV_OK; /* per-stage status carries the failure */
            goto unlock;
        }
        hBindMem = pOut->hDup;
    }

    /* 1. Reserve a fixed VA range in our VAS (mirrors step17 item 3, but at
     *    the caller's chosen address instead of letting RM pick one).
     *
     * PAGE SIZE AND ALIGNMENT -- this is what made every bind fail.
     *
     * With no _PAGE_SIZE hint in `attr`, `dmaNvos32ToPageSizeAttr` returns
     * RM_ATTR_PAGE_SIZE_DEFAULT, and `gvaspaceApplyDefaultAlignment_IMPL`
     * (gpu_vaspace.c) then does:
     *
     *     maxPageSize = bigPageSize;                       // 64 KiB
     *     *pSize  = RM_ALIGN_UP(*pSize, maxPageSize);      // 4 KiB -> 64 KiB
     *     *pAlign = NV_MAX(*pAlign, NV_MAX(maxPageSize, compPageSize));
     *
     * so a 4 KiB request becomes a 64 KiB-sized, 64 KiB-aligned one. The
     * fixed-address branch of `eheapAlloc` (eheap_old.c) is then blunt:
     *
     *     if (desiredOffset % offsetAlign) goto failed;    // -> NV_ERR_NO_MEMORY
     *
     * NVK allocates from the TOP of its heap DOWNWARD in 4 KiB steps, so its
     * first binds land on addresses like 0x3ffdf3e000 and 0x3ffdfae000 --
     * both 4 KiB-aligned, neither 64 KiB-aligned. `0x...e000 % 0x10000 != 0`,
     * so EVERY such bind failed with NV_ERR_NO_MEMORY (0x51), surfaced by
     * `virtmemAllocResources` as NV_ERR_INSUFFICIENT_RESOURCES (0x1a), no
     * matter how the VA space was sized. This was NOT a VA-space-size problem.
     *
     * The fix is the same one NVIDIA's own UVM path uses
     * (`nvGpuOpsAllocVirtual`, nv_gpu_ops.c): ask for 4 KiB pages explicitly
     * and force the alignment, which makes `gvaspaceApplyDefaultAlignment`
     * skip the bump ("the client may force alignment if it is known the VA
     * range will not be mapped to compressed physical memory" -- true here,
     * VM_BIND refuses a non-zero PTE kind).
     *
     * The alignment UNIT differs between the two paths, and only the physical
     * one normalises it: `memmgrAllocDetermineAlignment_GM107` does
     * `(*pAlign)--  // convert to (alignment-1)`, while the virtual path goes
     * straight from `pFbAllocInfo->align = pAllocParams->alignment` to
     * `align = pFbAllocInfo->align + 1` -- which reads like the VIRTUAL path
     * wanting the mask (4095) where the SDK header says "requested alignment"
     * (4096). Both were tried on the real RTX and the hardware settled it:
     * 4095 -> NV_ERR_INVALID_ARGUMENT (0x1f), 4096 -> NV_OK. The SDK's plain
     * reading wins; the `+1` is absorbed downstream. */
    {
        NV_MEMORY_ALLOCATION_PARAMS params;

        portMemSet(&params, 0, sizeof(params));
        params.owner = HEAP_OWNER_RM_CLIENT_GENERIC;
        params.type = NVOS32_TYPE_IMAGE;
        params.size = size;
        params.attr = DRF_DEF(OS32, _ATTR, _LOCATION, _PCI) |
                      DRF_DEF(OS32, _ATTR, _PAGE_SIZE, _4KB);
        params.attr2 = NVOS32_ATTR2_NONE;
        params.flags = NVOS32_ALLOC_FLAGS_VIRTUAL |
                       NVOS32_ALLOC_FLAGS_FIXED_ADDRESS_ALLOCATE |
                       NVOS32_ALLOC_FLAGS_ALIGNMENT_FORCE;
        params.alignment = 4096ULL;
        params.hVASpace = hVas;
        params.offset = requestedVA;
        status = clientGenResourceHandle(pRsClient, &pOut->hVirt);
        if (status != NV_OK) goto free_dup;
        pOut->virtStatus = pRmApi->AllocWithHandle(pRmApi, hCtxClient,
                                                   hCtxDevice, pOut->hVirt,
                                                   NV50_MEMORY_VIRTUAL,
                                                   &params, sizeof(params));
        nv_printf(0, "[eclipse-rm-trace] vm_bind_map: VA reserve @0x%llx (%llu B) "
                     "4KB-pages align=0x1000 -> 0x%x hVirt=0x%x "
                     "(vas base=0x%llx size=0x%llx)\n",
                  (unsigned long long)requestedVA, (unsigned long long)size,
                  pOut->virtStatus, pOut->hVirt,
                  (unsigned long long)g_vasGrantedBase[gpuInstance],
                  (unsigned long long)g_vasGrantedSize[gpuInstance]);
        if (pOut->virtStatus != NV_OK) { status = NV_OK; goto free_dup; }
    }

    /* 1b. Program the client's requested PTE kind into the memory descriptor,
     * so the Map below writes it into every PTE -- exactly what Linux nouveau
     * does (nouveau_uvmm passes the VM_BIND op's kind verbatim down to the
     * PTE writer). NVK bakes the SAME kind into its texture/RT/ZETA
     * descriptors, so the PTE view and the engine view must agree. On real
     * TU106 this was the "compositor renders fine / glxcube+glxgears draw
     * garbage" split: depth surfaces ask for the UNCOMPRESSED Z kinds
     * (Z16=0x01, S8Z24=0x03), which the Rust layer misclassified as
     * "compressed" and silently stripped to the generic kind. A genuinely
     * COMPRESSIBLE kind (0x8..0xF) is converted to its uncompressed pair by
     * the RM's own HAL (memmgrGetUncompressedKind_TU102): correct bytes, no
     * comptags programmed.
     *
     * That downgrade is a CHOICE, not a limitation, this is the one place that
     * makes it, and bHonourCompressedKind is how the caller declines it. The
     * DEFAULT IS TO DOWNGRADE: the Rust layer passes 1 only behind
     * nvidia.gem_comptags and only once eclipse_rm_comptag_caps says this GPU
     * derives the line from the physical address. Passing 1 on a GPU in the
     * one-to-FOUR mode, or with the compbit backing disabled, would hand the
     * engine a line that describes other bytes. On Turing there is no comptag allocator to lack: the line
     * is a slice of the surface's physical address
     * (memmgrDetermineComptag_TU102 = 1 + physAddr[35:16]), and if a
     * compressible kind reached memdescSetPteKind unchanged, the Map below
     * would reach kgmmuFieldSetKindCompTags, which derives the line itself via
     * bPhysBasedComptags. What stops it is the allocation preconditions
     * (scrub-on-free, a 64 KiB page in VRAM, one of the two one-to-one modes)
     * and the fact that getting a kind wrong here does not return an error --
     * it hands the engine someone else's compression state. The long version
     * is at pte_kind_is_supported in drivers/src/display/nouveau_uapi.rs.
     * PITCH (0) keeps the memdesc default -- nothing to program.
     *
     * The memdesc is the GEM object's: the kind sticks for later maps of the
     * same BO, which matches NVK's model (one surface layout per BO). */
    if (pteKind != 0)
    {
        MemoryManager *pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);
        Memory *pMemory = NULL;
        NvU32 kind = pteKind;
        if (!bHonourCompressedKind &&
            memmgrIsKind_HAL(pMemoryManager, FB_IS_KIND_COMPRESSIBLE, kind))
        {
            kind = memmgrGetUncompressedKind_HAL(pGpu, pMemoryManager, kind, NV_FALSE);
        }
        if (memGetByHandle(pGemClient, hMemory, &pMemory) == NV_OK &&
            pMemory->pMemDesc != NULL)
        {
            memdescSetPteKind(pMemory->pMemDesc, kind);
            /* "ECLIPSE-GR" tag: promoted to a LIVE dmesg/serial line by the
             * kernel's log sink even at LOG=error. That visibility caught the
             * PTE-kind bug (#1014) -- but a game binds dozens of surfaces per
             * second, and each ~150-char live serial line costs ~13 ms at
             * 115200 baud, flooding the console and stealing frame time. Now
             * that the kind path is proven, only the informative cases stay:
             * the first 8 binds (boot-time evidence) and any compressible ->
             * uncompressed conversion. Plain pass-through binds are silent. */
            {
                static NvU32 s_kind_trace = 0;
                NvU32 n = ++s_kind_trace;
                if (n <= 8 || kind != pteKind)
                {
                    nv_printf(0, "[eclipse-rm-trace] ECLIPSE-GR kind: 0x%x%s -> hMemory=0x%x (requested 0x%x)%s\n",
                              kind, (kind != pteKind) ? " (uncompressed pair)" : "",
                              hMemory, pteKind,
                              (n == 8 && kind == pteKind) ? " [further pass-through binds not traced]" : "");
                }
            }
        }
        else
        {
            nv_printf(0, "[eclipse-rm-trace] ECLIPSE-GR kind: 0x%x requested but hMemory=0x%x has no memdesc -- default kind\n",
                      pteKind, hMemory);
        }
    }

    /* 2. Bind the real memory into that range.
     *
     * `pDmaOffset` is IN/OUT, and what the IN half MEANS depends on
     * NVOS46_FLAGS_DMA_OFFSET_FIXED. In `dmaAllocMap` (dma.c):
     *
     *     if (FLD_TEST_DRF(OS46, _FLAGS, _DMA_OFFSET_FIXED, _TRUE, ...))
     *         vaddr = pDmaMappingInfo->DmaOffset;             // ABSOLUTE VA
     *     else
     *         vaddr = baseVirtAddr + pDmaMappingInfo->DmaOffset;  // RELATIVE
     *
     * and, because NV50_MEMORY_VIRTUAL sets `bReserveVaOnAlloc`, RM forces
     * _DMA_UNICAST_REUSE_ALLOC_TRUE for us and then bounds-checks the result
     * against the reservation:
     *
     *     NV_ASSERT_OR_RETURN(vaddr >= baseVirtAddr,               NV_ERR_INVALID_OFFSET);
     *     NV_ASSERT_OR_RETURN(vaddr < baseVirtAddr + virtSize,     NV_ERR_INVALID_OFFSET);
     *
     * _DMA_OFFSET_FIXED is set because that is what we actually mean -- a bind
     * at ONE exact address -- so the bounds check above is satisfied by
     * construction and no relative reading is left to get wrong. (Both forms
     * were tried on the real RTX and returned the same status, which is what
     * ruled the offset out as the cause and pointed at the page size below.)
     *
     * THE PAGE SIZE OF THE MAPPING, which is what actually failed.
     *
     * `dmaAllocMapping_GM107` picks the mapping page size from the OS46 flags,
     * and _PAGE_SIZE_DEFAULT does NOT mean "4 KiB":
     *
     *     case NVOS46_FLAGS_PAGE_SIZE_DEFAULT:
     *     case NVOS46_FLAGS_PAGE_SIZE_BOTH:
     *         pageSize = memdescGetPageSize(pTempMemDesc, ...);  // the PHYSICAL alloc's
     *     case NVOS46_FLAGS_PAGE_SIZE_4KB:
     *         pageSize = RM_PAGE_SIZE;
     *
     * Our GEM VRAM comes from a default RM allocation, so its memdesc page
     * size is the big page (64 KiB). Mapping into an EXISTING virtual
     * allocation then runs:
     *
     *     vaLo = RM_ALIGN_DOWN(*pVaddr, pageSize);
     *     if (((*pVaddr - vaLo) != 0) && ((*pVaddr - vaLo) != pageOffset))
     *         return NV_ERR_INVALID_OFFSET;
     *
     * With pageSize = 64 KiB and *pVaddr = 0x3ffffff000 (4 KiB-aligned, not
     * 64 KiB-aligned), vaLo = 0x3fffff0000 and the difference is 0xf000 --
     * neither 0 nor the physical page offset (0, the VRAM is big-page
     * aligned). Hence NV_ERR_INVALID_OFFSET (0x37), identically for the fixed
     * and the relative form, because `*pVaddr` is the same address either way.
     *
     * So ask for 4 KiB PTEs explicitly, matching the 4 KiB VA reservation.
     * Mapping at a SMALLER page size than the physical granularity is the
     * safe direction: the `physPageSize < pageSize` override above only
     * triggers the other way round.
     *
     * Cost: 4 KiB PTEs for every bind, where a 64 KiB-aligned buffer could
     * use big pages. That is a page-table-size and TLB-reach cost, not a
     * correctness one, and NVK's 4 KiB-granular VA layout is what forces it.
     * The DEFAULT form is kept as a fallback so a boot log still shows both
     * statuses if 4 KiB is ever refused for a given allocation. */
    {
        pOut->actualVA = requestedVA;
        /* boOffset: the uAPI binds (bo, bo_offset) -> VA, and Map's 6th
         * argument is exactly that offset into hMemory. It was hardcoded to
         * 0, which maps the WRONG PAGES for any suballocated bind (every
         * observed bind so far had bo_offset=0, so this had not bitten yet
         * -- but it would have, silently, as corrupted rendering). */
        pOut->mapStatus = eclipseRmApiMapDma(pRmApi, hCtxClient,
                                      hCtxDevice,
                                      pOut->hVirt, hBindMem,
                                      boOffset, size,
                                      DRF_DEF(OS46, _FLAGS, _DMA_OFFSET_FIXED, _TRUE) |
                                      DRF_DEF(OS46, _FLAGS, _PAGE_SIZE, _4KB),
                                      &pOut->actualVA);
        nv_printf(0, "[eclipse-rm-trace] vm_bind_map: Map FIXED@0x%llx 4KB-PTEs -> 0x%x actualVA=0x%llx\n",
                  (unsigned long long)requestedVA, pOut->mapStatus,
                  (unsigned long long)pOut->actualVA);
        if (pOut->mapStatus != NV_OK)
        {
            pOut->actualVA = requestedVA;
            pOut->mapStatus = eclipseRmApiMapDma(pRmApi, hCtxClient,
                                          hCtxDevice,
                                          pOut->hVirt, hBindMem,
                                          boOffset, size,
                                          DRF_DEF(OS46, _FLAGS, _DMA_OFFSET_FIXED, _TRUE),
                                          &pOut->actualVA);
            nv_printf(0, "[eclipse-rm-trace] vm_bind_map: Map FIXED@0x%llx default-PTEs -> 0x%x actualVA=0x%llx\n",
                      (unsigned long long)requestedVA, pOut->mapStatus,
                      (unsigned long long)pOut->actualVA);
        }
        /* The VA the GPU ends up using MUST be the one userspace asked for:
         * NVK has already baked `requestedVA` into descriptors and shader
         * addresses by the time it calls VM_BIND, so a mapping placed
         * anywhere else is worse than no mapping at all -- it reads as
         * success and then faults (or corrupts) at draw time. RM rounding
         * the request is exactly what the alignment work above prevents;
         * this check is what makes a regression there loud instead of
         * silent. */
        if (pOut->mapStatus == NV_OK && pOut->actualVA != requestedVA)
        {
            nv_printf(0, "[eclipse-rm-trace] vm_bind_map: REFUSING -- RM placed the mapping at "
                         "0x%llx but 0x%llx was requested\n",
                      (unsigned long long)pOut->actualVA,
                      (unsigned long long)requestedVA);
            eclipseRmApiUnmapDma(pRmApi, hCtxClient, hCtxDevice,
                          pOut->hVirt, NV04_MAP_MEMORY_FLAGS_NONE, pOut->actualVA, size);
            pOut->mapStatus = NV_ERR_INVALID_ADDRESS;
        }
        if (pOut->mapStatus != NV_OK)
        {
            pRmApi->Free(pRmApi, hCtxClient, pOut->hVirt);
            pOut->hVirt = 0;
            goto free_dup;
        }
    }
    status = NV_OK;
    goto unlock;

free_dup:
    /* Nothing is mapped, so the context has no reason to keep a reference to
     * the GEM object. The object itself is untouched: the shared client's
     * handle is what owns it. */
    if (pOut->hDup != 0)
    {
        pRmApi->Free(pRmApi, hCtxClient, pOut->hDup);
        pOut->hDup = 0;
    }

unlock:
    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/* Undo one eclipse_rm_vm_bind_map. `ctxIdx` and `hDup` have to be the ones
 * that bind returned: `hVirt` and `hDup` exist only in that context's client,
 * so a free against any other client would either miss or hit whatever else
 * happens to carry the same handle number. `hDup` is 0 for a bind that needed
 * no dup (ctx0). */
NV_STATUS eclipse_rm_vm_bind_unmap(NvU32 gpuInstance, NvU32 ctxIdx, NvU32 hVirt,
                                   NvU32 hDup, NvU64 size, NvU64 va)
{
    OBJGPU *pGpu;
    RM_API *pRmApi;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    NvU32 hCtxClient = 0;
    NvU32 hCtxDevice = 0;

    if (!g_grAllocDone[gpuInstance] || hVirt == 0 || ctxIdx >= ECLIPSE_MAX_CTX)
    {
        return NV_ERR_INVALID_STATE;
    }
    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return NV_ERR_INVALID_ARGUMENT;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    /* Own the GPU device lock across the RMAPI_GPU_LOCK_INTERNAL calls below;
     * see eclipse_rm_gem_alloc for why (rpc.c:9834 / SMP VMAR deadlock). */
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pRmApi = rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL);

    _eclipse_rm_ctx_handles(gpuInstance, ctxIdx, &hCtxClient, &hCtxDevice);
    status = eclipseRmApiUnmapDma(pRmApi, hCtxClient, hCtxDevice,
                           hVirt, NV04_MAP_MEMORY_FLAGS_NONE, va, size);
    nv_printf(0, "[eclipse-rm-trace] vm_bind_unmap: ctx%u Unmap -> 0x%x\n", ctxIdx, status);
    /* Free the virtual allocation UNCONDITIONALLY. Freeing an
     * NV50_MEMORY_VIRTUAL tears down any mappings still under it, so this
     * is safe after a failed Unmap -- and gating it on Unmap's success is
     * how a VA reservation leaked forever: the eheap keeps the range
     * occupied, every later fixed-VA reserve at that address fails with
     * NV_ERR_NO_MEMORY (0x51), and in a VAS shared by all clients that
     * condemned every Mesa device after the first (vkCreateDevice -13). */
    {
        NV_STATUS freeStatus = pRmApi->Free(pRmApi, hCtxClient, hVirt);
        nv_printf(0, "[eclipse-rm-trace] vm_bind_unmap: Free hVirt -> 0x%x\n", freeStatus);
        if (status == NV_OK)
        {
            status = freeStatus;
        }
    }
    /* And the context's reference to the GEM object, which only this bind
     * held. Freed AFTER the virtual allocation, so the mapping is gone before
     * the handle it was made through: the other order leaves the RM unwinding
     * a mapping whose source handle has just been taken away. Dropping a dup
     * never frees the memory -- GEM_FREE's handle in the shared client is
     * what does that. */
    if (hDup != 0)
    {
        NV_STATUS dupStatus = pRmApi->Free(pRmApi, hCtxClient, hDup);
        nv_printf(0, "[eclipse-rm-trace] vm_bind_unmap: Free hDup=0x%x -> 0x%x\n",
                  hDup, dupStatus);
        if (status == NV_OK)
        {
            status = dupStatus;
        }
    }

    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

typedef struct EclipseExecSubmit
{
    NvU32 lookupStatus;
    NvU32 mapStatus;
    NvU32 tokenStatus;
    NvU32 submitStatus;
    NvU32 workToken;
    NvU32 runlistId;
    NvU32 gpPutAfter;
} EclipseExecSubmit;

/* Generalizes step18's submission mechanics (GP entry + GPPut + doorbell)
 * for a caller-supplied (pushVA, pushLenBytes) instead of a method stream
 * we write ourselves. Does NOT touch the pushbuffer's CONTENTS -- the
 * caller (via VM_BIND) already wrote whatever it wants executed at pushVA.
 * Ring slot comes from the USERD's own live GPPut/GPGet (not a separate
 * shadow counter), so this composes correctly with step18/step19 or a
 * prior call having already advanced the ring in the same boot. */
NV_STATUS eclipse_rm_exec_submit(NvU32 gpuInstance, NvU32 ctxIdx, NvU64 pushVA, NvU32 pushLenBytes,
                                  EclipseExecSubmit *pOut)
{
    OBJGPU *pGpu;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    NvU32 hCtxClient = 0;
    NvU32 hCtxDevice = 0;
    KernelChannel *pKernelChannel = NULL;
    KernelFifo *pKernelFifo;
    MemoryManager *pMemoryManager;
    Memory *pBufMemory = NULL;
    MEMORY_DESCRIPTOR *pBufMemDesc = NULL;
    MEMORY_DESCRIPTOR *pUserdMemDesc = NULL;
    NvU8 *pBufCpu = NULL;
    NvU8 *pUserdCpu = NULL;
    NvU32 userdFlags = TRANSFER_FLAGS_USE_BAR1 |
                       TRANSFER_FLAGS_SHADOW_ALLOC |
                       TRANSFER_FLAGS_SHADOW_INIT_MEM;
    /* Per-process context: ctxIdx 0 submits on the compositor's singleton
     * channel (unchanged); ctxIdx >= 1 submits on a GL client's OWN GPFIFO
     * channel/buffer built by eclipse_rm_ctx_alloc, so two processes never
     * trample each other's ring. The client (g_grAllocCache[gpuInstance].hClient) is shared. */
    NvU32 hChannel, hPhysBuf;
    NvBool chanReady;

    if (pOut == NULL || ctxIdx >= ECLIPSE_MAX_CTX || pushLenBytes == 0 || (pushLenBytes % 4) != 0)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->lookupStatus = 0xFFFFFFFF;
    pOut->mapStatus    = 0xFFFFFFFF;
    pOut->tokenStatus  = 0xFFFFFFFF;
    pOut->submitStatus = 0xFFFFFFFF;

    /* The channel this submits to is looked up in THIS card's slot below, so
     * it can no longer be another card's; what is left to check is that the
     * card has a slot at all. */
    if (!eclipseLadderSlot(gpuInstance, "exec_submit"))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    chanReady = (ctxIdx == 0) ? g_grChanDone[gpuInstance] : g_ctxDone[gpuInstance][ctxIdx];
    if (!chanReady)
    {
        return NV_ERR_INVALID_STATE; /* run step17 (or CHANNEL_ALLOC / ctx_alloc) first */
    }
    hChannel = (ctxIdx == 0) ? g_grChanCache[gpuInstance].hChannel : g_ctxAlloc[gpuInstance][ctxIdx].hChannel;
    hPhysBuf = (ctxIdx == 0) ? g_grChanCache[gpuInstance].hPhysBuf : g_ctxAlloc[gpuInstance][ctxIdx].hPhysBuf;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pKernelFifo = GPU_GET_KERNEL_FIFO(pGpu);
    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);

    /* 1. Locate the live channel + USERD (same lookup as step18; the
     *    channel's OWN ring buffer, not the caller's push buffer -- we
     *    only change what the ring's GP entry points at). */
    {
        NvU32 subdevInst;
        /* The objects looked up below are the CONTEXT's, so they are named
         * under the context's own client; only ctx0 is still on the shared
         * ladder's. */
        _eclipse_rm_ctx_handles(gpuInstance, ctxIdx, &hCtxClient, &hCtxDevice);
        (void)hCtxDevice;
        status = serverGetClientUnderLock(&g_resServ, hCtxClient, &pRsClient);
        if (status == NV_OK)
            status = CliGetKernelChannel(pRsClient, hChannel, &pKernelChannel);
        if (status == NV_OK)
            status = memGetByHandle(pRsClient, hPhysBuf, &pBufMemory);
        if (status == NV_OK)
        {
            pBufMemDesc = pBufMemory->pMemDesc;
            subdevInst = gpumgrGetSubDeviceInstanceFromGpu(pGpu);
            pUserdMemDesc = pKernelChannel->pUserdSubDeviceMemDesc[subdevInst];
            if (pBufMemDesc == NULL || pUserdMemDesc == NULL)
                status = NV_ERR_INVALID_STATE;
        }
        pOut->lookupStatus = status;
        nv_printf(0, "[eclipse-rm-trace] exec_submit: lookup -> 0x%x\n", pOut->lookupStatus);
        if (status != NV_OK) goto report;
    }

    /* 2. CPU-map the ring (sysmem, direct) and USERD (vidmem, via BAR1). */
    {
        pBufCpu = memmgrMemDescBeginTransfer(pMemoryManager, pBufMemDesc, TRANSFER_FLAGS_NONE);
        pUserdCpu = memmgrMemDescBeginTransfer(pMemoryManager, pUserdMemDesc, userdFlags);
        pOut->mapStatus = (pBufCpu != NULL && pUserdCpu != NULL) ? NV_OK : NV_ERR_GENERIC;
        nv_printf(0, "[eclipse-rm-trace] exec_submit: CPU map -> 0x%x\n", pOut->mapStatus);
        if (pOut->mapStatus != NV_OK) goto report;
    }

    /* 3. Work-submit token (cheap to recompute; step18 does the same). */
    {
        pOut->tokenStatus = kfifoGenerateWorkSubmitToken(pGpu, pKernelFifo, pKernelChannel,
                                                         &pOut->workToken, NV_TRUE);
        pOut->runlistId = kchannelGetRunlistId(pKernelChannel);
        nv_printf(0, "[eclipse-rm-trace] exec_submit: work token -> 0x%x token=0x%x runlist=%u\n",
                  pOut->tokenStatus, pOut->workToken, pOut->runlistId);
        if (pOut->tokenStatus != NV_OK) goto report;
    }

    /* 4. GP entry pointing at the CALLER's (pushVA, pushLenBytes). */
    {
        volatile Nvc46fControl *pUserd = (volatile Nvc46fControl *)pUserdCpu;
        NvU32 entries = ECLIPSE_CHAN_GPFIFO_ENTRIES;
        NvU32 put = pUserd->GPPut % entries;
        NvU32 get = pUserd->GPGet % entries;
        NvU32 used = (put + entries - get) % entries;
        volatile NvU32 *gp;
        NvU32 gpEntry0, gpEntry1;

        if (used >= entries - 1)
        {
            /* Print the raw ring state, not just "busy": the only way this
             * fires is GPGet failing to advance, and the numbers say whether
             * the channel is simply behind (get moving, put ahead) or wedged
             * (get frozen at one value while put ran away). Once per distinct
             * state -- see the signaled path for why. */
            static NvU32 lastPut = 0xFFFFFFFF, lastGet = 0xFFFFFFFF;
            if (put != lastPut || get != lastGet)
            {
                lastPut = put;
                lastGet = get;
                nv_printf(0, "[eclipse-rm-trace] exec_submit: RING FULL GPPut=%u GPGet=%u "
                             "(put=%u get=%u used=%u entries=%u)\n",
                          pUserd->GPPut, pUserd->GPGet, put, get, used, entries);
            }
            pOut->submitStatus = NV_ERR_BUSY_RETRY; /* ring full, leave 1 slot margin */
            goto report;
        }

        gp = (volatile NvU32 *)(pBufCpu + ECLIPSE_CHAN_GPFIFO_OFF) + (NvU64)put * 2;
        gpEntry0 = DRF_DEF(906F, _GP_ENTRY0, _NO_CONTEXT_SWITCH, _FALSE) |
                   DRF_NUM(906F, _GP_ENTRY0, _GET, NvU64_LO32(pushVA) >> 2);
        gpEntry1 = DRF_NUM(906F, _GP_ENTRY1, _GET_HI, NvU64_HI32(pushVA)) |
                   DRF_NUM(906F, _GP_ENTRY1, _LENGTH, pushLenBytes / 4) |
                   DRF_DEF(906F, _GP_ENTRY1, _LEVEL, _MAIN);
        gp[0] = gpEntry0;
        gp[1] = gpEntry1;
        osFlushCpuWriteCombineBuffer();

        pUserd->GPPut = (put + 1) % entries;
        pOut->gpPutAfter = pUserd->GPPut;
        osFlushCpuWriteCombineBuffer();

        status = kbusFlushPcieForBar0Doorbell_HAL(pGpu, GPU_GET_KERNEL_BUS(pGpu));
        if (status == NV_OK)
        {
            status = kfifoUpdateUsermodeDoorbell_HAL(pGpu, pKernelFifo,
                                                     pOut->workToken);
        }
        pOut->submitStatus = status;
        nv_printf(0, "[eclipse-rm-trace] exec_submit: pushVA=0x%llx len=%u slot=%u -> 0x%x\n",
                  pushVA, pushLenBytes, put, pOut->submitStatus);
    }

report:
    if (pBufCpu != NULL)
        memmgrMemDescEndTransfer(pMemoryManager, pBufMemDesc, TRANSFER_FLAGS_NONE);
    if (pUserdCpu != NULL)
        memmgrMemDescEndTransfer(pMemoryManager, pUserdMemDesc, userdFlags);

    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return NV_OK; /* per-stage statuses carry any failure */
}

/* Fixed scratch offsets inside the step17 channel buffer for the KERNEL's
 * own tracking fence -- distinct from step18's own semaphores (0x8000/
 * 0x8040) and the GPFIFO ring (0xC000..0xC400, ECLIPSE_CHAN_GPFIFO_ENTRIES
 * * 8 B). Only `eclipse_rm_exec_submit_signaled` ever touches these. */
#define ECLIPSE_FENCE_SEM_OFF 0x8080 /* semaphore landing zone (this call's own) */
#define ECLIPSE_FENCE_PB_OFF  0x9000 /* tiny method stream: one host SEM RELEASE */

/* Mirror of EclipseExecSubmit's fields, plus the fence half. */
typedef struct EclipseExecSignal
{
    NvU32 lookupStatus;
    NvU32 mapStatus;
    NvU32 tokenStatus;
    NvU32 submitStatus;     /* caller's pushbuffer GP entry */
    NvU32 fenceSubmitStatus;/* kernel's own fence GP entry + doorbell (covers both) */
    NvU32 fenceWaitStatus;  /* NV_OK = fence landed; 0x65 = timeout */
    NvU32 fenceValue;       /* CPU readback of the fence semaphore */
    NvU32 workToken;
    NvU32 runlistId;
    NvU64 fenceSemPhys;     /* PHYSICAL address of the fence semaphore in the
                            * channel's (sysmem) buffer. When timeoutMs == 0 the
                            * call SUBMITS but does NOT poll -- the caller then
                            * polls this address itself via phys_to_virt WITHOUT
                            * holding the RM gate, so a slow/hung fence never
                            * starves the compositor. Always set once the submit
                            * reaches the doorbell (fenceSubmitStatus computed). */
} EclipseExecSignal;

/*
 * Generalizes `eclipse_rm_exec_submit` by appending a SECOND, kernel-authored
 * GP entry right after the caller's own pushbuffer: a single host semaphore
 * RELEASE (byte-for-byte the same method encoding step18 already uses for
 * its own host semaphore) writing `fencePayload` to a fixed scratch offset
 * in the channel's OWN buffer -- never the caller's buffer, so this still
 * never touches pushbuffer CONTENT the caller controls. Both GP entries are
 * written before the doorbell rings once (the host FIFO fetches everything
 * up to the new GPPut on one doorbell, same as a real multi-push submit).
 *
 * The release is issued with RELEASE_WFI_EN (documented in
 * docs/README-nouveau-uapi.md): the host waits for the channel's engines to
 * go idle before writing the payload, so a landed fence proves the GR/CE
 * ENGINE finished executing the caller's entry -- a real dma_fence
 * equivalent, without having to know which engine class the caller's content
 * bound. It used to be WFI_DIS, which only proved the PBDMA had *fetched* the
 * entry; every NVK syncobj resolves against this payload, so Mesa and wlroots
 * were reusing staging memory and sampling textures the GPU was still
 * writing (partial uploads, stale tiles, garbage in fresh surfaces).
 */
NV_STATUS eclipse_rm_exec_submit_signaled(NvU32 gpuInstance, NvU32 ctxIdx, NvU64 pushVA, NvU32 pushLenBytes,
                                           NvU32 fencePayload, NvU32 timeoutMs,
                                           EclipseExecSignal *pOut)
{
    OBJGPU *pGpu;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    NvU32 hCtxClient = 0;
    NvU32 hCtxDevice = 0;
    KernelChannel *pKernelChannel = NULL;
    KernelFifo *pKernelFifo;
    MemoryManager *pMemoryManager;
    Memory *pBufMemory = NULL;
    MEMORY_DESCRIPTOR *pBufMemDesc = NULL;
    MEMORY_DESCRIPTOR *pUserdMemDesc = NULL;
    NvU8 *pBufCpu = NULL;
    NvU8 *pUserdCpu = NULL;
    NvU32 userdFlags = TRANSFER_FLAGS_USE_BAR1 |
                       TRANSFER_FLAGS_SHADOW_ALLOC |
                       TRANSFER_FLAGS_SHADOW_INIT_MEM;
    /* Per-process context: ctxIdx 0 = compositor singleton (unchanged); >= 1 =
     * a GL client's own channel/buffer. The kernel fence scratch lives in the
     * SELECTED context's buffer (bufGpuVA), never the caller's push buffer. */
    NvU32 hChannel, hPhysBuf;
    NvU64 bufGpuVA;
    NvBool chanReady;

    if (pOut == NULL || ctxIdx >= ECLIPSE_MAX_CTX || pushLenBytes == 0 || (pushLenBytes % 4) != 0)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->lookupStatus      = 0xFFFFFFFF;
    pOut->mapStatus         = 0xFFFFFFFF;
    pOut->tokenStatus       = 0xFFFFFFFF;
    pOut->submitStatus      = 0xFFFFFFFF;
    pOut->fenceSubmitStatus = 0xFFFFFFFF;
    pOut->fenceWaitStatus   = 0xFFFFFFFF;

    /* See eclipse_rm_exec_submit: this card's own slot. */
    if (!eclipseLadderSlot(gpuInstance, "exec_submit_signaled"))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    chanReady = (ctxIdx == 0) ? g_grChanDone[gpuInstance] : g_ctxDone[gpuInstance][ctxIdx];
    if (!chanReady)
    {
        return NV_ERR_INVALID_STATE; /* run step17 (or CHANNEL_ALLOC / ctx_alloc) first */
    }
    hChannel = (ctxIdx == 0) ? g_grChanCache[gpuInstance].hChannel : g_ctxAlloc[gpuInstance][ctxIdx].hChannel;
    hPhysBuf = (ctxIdx == 0) ? g_grChanCache[gpuInstance].hPhysBuf : g_ctxAlloc[gpuInstance][ctxIdx].hPhysBuf;
    bufGpuVA = (ctxIdx == 0) ? g_grChanCache[gpuInstance].bufGpuVA : g_ctxAlloc[gpuInstance][ctxIdx].bufGpuVA;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pKernelFifo = GPU_GET_KERNEL_FIFO(pGpu);
    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);

    /* 1+2. Same lookup + CPU mapping as eclipse_rm_exec_submit. */
    {
        NvU32 subdevInst;
        /* The objects looked up below are the CONTEXT's, so they are named
         * under the context's own client; only ctx0 is still on the shared
         * ladder's. */
        _eclipse_rm_ctx_handles(gpuInstance, ctxIdx, &hCtxClient, &hCtxDevice);
        (void)hCtxDevice;
        status = serverGetClientUnderLock(&g_resServ, hCtxClient, &pRsClient);
        if (status == NV_OK)
            status = CliGetKernelChannel(pRsClient, hChannel, &pKernelChannel);
        if (status == NV_OK)
            status = memGetByHandle(pRsClient, hPhysBuf, &pBufMemory);
        if (status == NV_OK)
        {
            pBufMemDesc = pBufMemory->pMemDesc;
            subdevInst = gpumgrGetSubDeviceInstanceFromGpu(pGpu);
            pUserdMemDesc = pKernelChannel->pUserdSubDeviceMemDesc[subdevInst];
            if (pBufMemDesc == NULL || pUserdMemDesc == NULL)
                status = NV_ERR_INVALID_STATE;
        }
        pOut->lookupStatus = status;
        nv_printf(0, "[eclipse-rm-trace] exec_submit_signaled: lookup -> 0x%x\n", pOut->lookupStatus);
        if (status != NV_OK) goto report;
    }
    {
        pBufCpu = memmgrMemDescBeginTransfer(pMemoryManager, pBufMemDesc, TRANSFER_FLAGS_NONE);
        pUserdCpu = memmgrMemDescBeginTransfer(pMemoryManager, pUserdMemDesc, userdFlags);
        pOut->mapStatus = (pBufCpu != NULL && pUserdCpu != NULL) ? NV_OK : NV_ERR_GENERIC;
        nv_printf(0, "[eclipse-rm-trace] exec_submit_signaled: CPU map -> 0x%x\n", pOut->mapStatus);
        if (pOut->mapStatus != NV_OK) goto report;
    }

    /* 3. Work-submit token. */
    {
        pOut->tokenStatus = kfifoGenerateWorkSubmitToken(pGpu, pKernelFifo, pKernelChannel,
                                                         &pOut->workToken, NV_TRUE);
        pOut->runlistId = kchannelGetRunlistId(pKernelChannel);
        if (pOut->tokenStatus != NV_OK) goto report;
    }

    /* 4. Write the caller's GP entry AND the kernel's own fence GP entry
     * (two consecutive ring slots), then ring the doorbell once for both --
     * the host FIFO fetches everything up to the new GPPut on one doorbell,
     * same as it would for any real multi-push submission. */
    {
        volatile Nvc46fControl *pUserd = (volatile Nvc46fControl *)pUserdCpu;
        NvU32 entries = ECLIPSE_CHAN_GPFIFO_ENTRIES;
        NvU32 put = pUserd->GPPut % entries;
        NvU32 get = pUserd->GPGet % entries;
        NvU32 used = (put + entries - get) % entries;
        NvU32 callerIdx, fenceIdx;
        volatile NvU32 *gp;
        volatile NvU32 *fencePb;
        NvU64 fenceVA = bufGpuVA + ECLIPSE_FENCE_SEM_OFF;
        NvU64 fencePbVA = bufGpuVA + ECLIPSE_FENCE_PB_OFF;
        NvU32 n = 0;

        if (used + 2 > entries - 1)
        {
            /* Once per distinct ring state: a wedged channel makes every
             * later EXEC land here, and an unthrottled line per attempt
             * buries the notifier dump under hundreds of identical rows. */
            static NvU32 lastPut = 0xFFFFFFFF, lastGet = 0xFFFFFFFF;
            if (put != lastPut || get != lastGet)
            {
                lastPut = put;
                lastGet = get;
                nv_printf(0, "[eclipse-rm-trace] exec_submit_signaled: RING FULL GPPut=%u GPGet=%u "
                             "(put=%u get=%u used=%u entries=%u, need 2 slots)\n",
                          pUserd->GPPut, pUserd->GPGet, put, get, used, entries);
            }
            pOut->submitStatus = NV_ERR_BUSY_RETRY; /* need 2 slots, ring too full */
            goto report;
        }

        /* Caller's entry. */
        callerIdx = put;
        gp = (volatile NvU32 *)(pBufCpu + ECLIPSE_CHAN_GPFIFO_OFF) + (NvU64)callerIdx * 2;
        gp[0] = DRF_DEF(906F, _GP_ENTRY0, _NO_CONTEXT_SWITCH, _FALSE) |
                DRF_NUM(906F, _GP_ENTRY0, _GET, NvU64_LO32(pushVA) >> 2);
        gp[1] = DRF_NUM(906F, _GP_ENTRY1, _GET_HI, NvU64_HI32(pushVA)) |
                DRF_NUM(906F, _GP_ENTRY1, _LENGTH, pushLenBytes / 4) |
                DRF_DEF(906F, _GP_ENTRY1, _LEVEL, _MAIN);
        pOut->submitStatus = NV_OK;

        /* Kernel's own tiny fence method stream, in the CHANNEL's buffer
         * (never the caller's). Clear the landing zone first. */
        *(volatile NvU32 *)(pBufCpu + ECLIPSE_FENCE_SEM_OFF) = 0;
        fencePb = (volatile NvU32 *)(pBufCpu + ECLIPSE_FENCE_PB_OFF);
        fencePb[n++] = ECLIPSE_PUSH_HDR(0, NVC46F_SEM_ADDR_LO, 5);
        fencePb[n++] = NvU64_LO32(fenceVA);
        fencePb[n++] = DRF_NUM(C46F, _SEM_ADDR_HI, _OFFSET, NvU64_HI32(fenceVA));
        fencePb[n++] = fencePayload;
        fencePb[n++] = 0; /* PAYLOAD_HI */
        fencePb[n++] = DRF_DEF(C46F, _SEM_EXECUTE, _OPERATION, _RELEASE) |
                       DRF_DEF(C46F, _SEM_EXECUTE, _RELEASE_WFI, _EN) |
                       DRF_DEF(C46F, _SEM_EXECUTE, _PAYLOAD_SIZE, _32BIT) |
                       DRF_DEF(C46F, _SEM_EXECUTE, _RELEASE_TIMESTAMP, _DIS);

        fenceIdx = (callerIdx + 1) % entries;
        gp = (volatile NvU32 *)(pBufCpu + ECLIPSE_CHAN_GPFIFO_OFF) + (NvU64)fenceIdx * 2;
        gp[0] = DRF_DEF(906F, _GP_ENTRY0, _NO_CONTEXT_SWITCH, _FALSE) |
                DRF_NUM(906F, _GP_ENTRY0, _GET, NvU64_LO32(fencePbVA) >> 2);
        gp[1] = DRF_NUM(906F, _GP_ENTRY1, _GET_HI, NvU64_HI32(fencePbVA)) |
                DRF_NUM(906F, _GP_ENTRY1, _LENGTH, n) |
                DRF_DEF(906F, _GP_ENTRY1, _LEVEL, _MAIN);
        osFlushCpuWriteCombineBuffer();

        pUserd->GPPut = (fenceIdx + 1) % entries;
        osFlushCpuWriteCombineBuffer();

        status = kbusFlushPcieForBar0Doorbell_HAL(pGpu, GPU_GET_KERNEL_BUS(pGpu));
        if (status == NV_OK)
        {
            status = kfifoUpdateUsermodeDoorbell_HAL(pGpu, pKernelFifo,
                                                     pOut->workToken);
        }
        pOut->fenceSubmitStatus = status;
        nv_printf(0, "[eclipse-rm-trace] exec_submit_signaled: pushVA=0x%llx len=%u slot=%u, fence slot=%u payload=%#x -> 0x%x\n",
                  pushVA, pushLenBytes, callerIdx, fenceIdx, fencePayload, status);
        if (status != NV_OK) goto report;
    }

    /* Publish the fence semaphore's PHYSICAL address so the caller can poll it
     * itself, WITHOUT holding the RM gate: phys_to_virt(fenceSemPhys) reads the
     * same u32 the inline poll below reads at pBufCpu + ECLIPSE_FENCE_SEM_OFF.
     *
     * CRITICAL: this 64 KiB buffer is NV01_MEMORY_SYSTEM and is NOT physically
     * contiguous -- its pages are scattered. The RM maps them CONTIGUOUS in VA
     * (so pBufCpu + off is right), but in PHYSICAL space page N is unrelated to
     * page 0. So we must ask memdescGetPhysAddr for the phys AT the fence offset
     * (it walks to the right page and adds the intra-page offset), NOT
     * phys(offset 0) + off -- that pointed at the wrong physical page, and the
     * caller's poll then read stale/garbage bytes, timed out on every EXEC, and
     * dragged the compositor to <1 fps (dead pointer). */
    pOut->fenceSemPhys = memdescGetPhysAddr(pBufMemDesc, AT_CPU, ECLIPSE_FENCE_SEM_OFF);

    /* 5. Poll the fence semaphore (1 ms ticks, caller-supplied timeout).
     * timeoutMs == 0 means ASYNC: submit only, don't poll -- the caller waits on
     * fenceSemPhys outside the gate. This is the path the nouveau-uAPI EXEC now
     * uses so a slow/hung fence never spins every other thread on the RM gate. */
    if (timeoutMs > 0)
    {
        volatile NvU32 *pFenceSem = (volatile NvU32 *)(pBufCpu + ECLIPSE_FENCE_SEM_OFF);
        NvU32 i;
        NvU32 limitMs = timeoutMs;
        for (i = 0; i < limitMs; i++)
        {
            if (*pFenceSem == fencePayload)
            {
                pOut->fenceWaitStatus = NV_OK;
                break;
            }
            os_delay_us(1000);
        }
        pOut->fenceValue = *pFenceSem;
        if (pOut->fenceWaitStatus != NV_OK)
        {
            pOut->fenceWaitStatus = NV_ERR_TIMEOUT;
        }
        nv_printf(0, "[eclipse-rm-trace] exec_submit_signaled: fence sem 0x%x (val=%#x expected=%#x @%u ms)\n",
                  pOut->fenceWaitStatus, pOut->fenceValue, fencePayload, i);
        /* On timeout, the PBDMA ring read pointer pinpoints WHERE it stalled and
         * the two outcomes need different fixes:
         *   GPGet advanced to GPPut  -> the fence GP entry WAS fetched/run (the
         *                               sem write just is not visible: coherency
         *                               / wrong buffer),
         *   GPGet stuck at the caller -> the PBDMA is blocked INSIDE Mesa's push
         *                               (a host semaphore acquire it waits on, or
         *                               an engine WFI that never completes on this
         *                               2nd context) and never reached our fence.
         * ctxIdx is in the message so a client (>=1) timeout is unmistakable. */
        if (pOut->fenceWaitStatus != NV_OK)
        {
            volatile Nvc46fControl *pUserdDbg = (volatile Nvc46fControl *)pUserdCpu;
            nv_printf(0, "[eclipse-rm-trace] exec_submit_signaled: ctx%u TIMEOUT ring GPGet=%u GPPut=%u\n",
                      ctxIdx, pUserdDbg->GPGet, pUserdDbg->GPPut);
        }
    }

report:
    if (pBufCpu != NULL)
        memmgrMemDescEndTransfer(pMemoryManager, pBufMemDesc, TRANSFER_FLAGS_NONE);
    if (pUserdCpu != NULL)
        memmgrMemDescEndTransfer(pMemoryManager, pUserdMemDesc, userdFlags);

    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return NV_OK; /* per-stage statuses carry any failure */
}

/* =========================================================================
 * Direct-submit fast path for the nouveau-uAPI EXEC ioctl.
 *
 * `eclipse_rm_exec_submit[_signaled]` above enter the RM on EVERY submission:
 * API + GPU locks, a resource-server lookup of the channel and buffer, a
 * fresh BAR1 mapping of the (vidmem) USERD via memmgrMemDescBeginTransfer --
 * which for TRANSFER_TYPE_PROCESSOR + USE_BAR1 is a memdescMapOld/memdescUnmap
 * pair, i.e. a BAR1 VA allocation, GMMU PTE writes and a kernel MMIO mapping,
 * torn down again at EndTransfer -- plus several nv_printf lines. All of that
 * is per-channel CONSTANT state; only the two ring entries, GPPut and the
 * doorbell change per submit. Real nouveau/NVK does exactly those three
 * things per submit and nothing else (the doorbell is even written from
 * userspace).
 *
 * `eclipse_rm_exec_fast_prepare` computes the constant half ONCE per context
 * (under the same locks the per-submit path used) and publishes it to the
 * Rust side, which then performs the per-submit half itself with no RM entry
 * at all: it writes GP entries into the ring page (sysmem, via phys_to_virt),
 * a host-semaphore RELEASE method stream into a per-slot scratch area (sysmem),
 * bumps GPPut through the persistent USERD mapping, and pokes the usermode
 * doorbell register in BAR0. The fence semaphore lands in a landing zone the
 * Rust side polls lazily from the syncobj layer, so EXEC no longer blocks the
 * CPU until the GPU catches up.
 *
 * Scratch layout in the 64 KiB channel buffer (nothing else touches it):
 *   0xA000..0xB000  128 x 32 B host SEM RELEASE streams, one per GPFIFO slot
 *                   (indexed by the ring slot the fence entry occupies, so a
 *                   stream is only ever rewritten once the PBDMA has consumed
 *                   the entry pointing at it -- ring wrap implies GPGet moved)
 *   0xB000          u32 landing zone; payloads are a per-context monotonic
 *                   sequence starting at 1, so "landed" is a wrapping compare
 *                   (sem - payload >= 0), never equality.
 *
 * The USERD mapping is released by `eclipse_rm_exec_fast_release`, which the
 * Rust side calls before `ctx_free` (after ensuring no submit is in flight).
 * ========================================================================= */

#define ECLIPSE_FAST_FENCE_PB_OFF  0xA000
#define ECLIPSE_FAST_FENCE_SEM_OFF 0xB000
#define ECLIPSE_FAST_SLOT_BYTES    32
#define ECLIPSE_FAST_CHK_VA        0x000000A5000123F0ULL
#define ECLIPSE_FAST_CHK_LEN       0x1F0

typedef struct EclipseExecFast
{
    NvU32 status;         /* NV_OK => every field below is valid */
    NvU32 workToken;
    NvU32 runlistId;
    NvU32 userdSize;
    NvU64 userdCpu;       /* kernel VA of the USERD: persistent BAR1 window */
    NvU64 fencePbPhys;    /* phys of the page at ECLIPSE_FAST_FENCE_PB_OFF */
    NvU64 fenceSemPhys;   /* phys of the u32 at ECLIPSE_FAST_FENCE_SEM_OFF */
    NvU64 gpfifoPhys;     /* phys of the ring page (ECLIPSE_CHAN_GPFIFO_OFF) */
    NvU64 bufGpuVA;
    NvU32 gpfifoEntries;
    NvU32 doorbellReg;    /* BAR0 byte offset of the usermode doorbell */
    NvU32 fencePbOff;
    NvU32 fenceSemOff;
    NvU32 gpfifoOff;
    NvU32 slotBytes;
    /* Encoding self-check, computed here with the SDK's DRF macros so the
     * Rust encoder can prove it agrees before its first real submit. */
    NvU32 chkGpEntry0;    /* GP_ENTRY0 for pushVA = ECLIPSE_FAST_CHK_VA */
    NvU32 chkGpEntry1;    /* GP_ENTRY1 for len   = ECLIPSE_FAST_CHK_LEN */
    NvU32 chkSemHdr;      /* ECLIPSE_PUSH_HDR(0, NVC46F_SEM_ADDR_LO, 5) */
    NvU32 chkSemAddrHi;   /* SEM_ADDR_HI for hi32(ECLIPSE_FAST_CHK_VA) */
    NvU32 chkSemExecute;  /* RELEASE, WFI EN (engine-completion fence), 32-bit, no timestamp */
    NvU32 userdGpGetOff;  /* offsetof(Nvc46fControl, GPGet) */
    NvU32 userdGpPutOff;  /* offsetof(Nvc46fControl, GPPut) */
} EclipseExecFast;

typedef struct EclipseFastMap
{
    MEMORY_DESCRIPTOR *pUserdMemDesc;
    void *pUserdCpu;
    void *pUserdPriv;
    NvBool mapped;
} EclipseFastMap;

static EclipseFastMap g_fastMap[ECLIPSE_MAX_CTX];

NV_STATUS eclipse_rm_exec_fast_prepare(NvU32 gpuInstance, NvU32 ctxIdx, EclipseExecFast *pOut)
{
    OBJGPU *pGpu;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    NvU32 hCtxClient = 0;
    NvU32 hCtxDevice = 0;
    KernelChannel *pKernelChannel = NULL;
    KernelFifo *pKernelFifo;
    Memory *pBufMemory = NULL;
    MEMORY_DESCRIPTOR *pBufMemDesc = NULL;
    MEMORY_DESCRIPTOR *pUserdMemDesc = NULL;
    NvU32 hChannel, hPhysBuf;
    NvU64 bufGpuVA;
    NvBool chanReady;

    if (pOut == NULL || ctxIdx >= ECLIPSE_MAX_CTX)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->status = 0xFFFFFFFF;

    if (!eclipseLadderSlot(gpuInstance, "exec_fast_prepare"))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    chanReady = (ctxIdx == 0) ? g_grChanDone[gpuInstance] : g_ctxDone[gpuInstance][ctxIdx];
    if (!chanReady)
    {
        return NV_ERR_INVALID_STATE;
    }
    hChannel = (ctxIdx == 0) ? g_grChanCache[gpuInstance].hChannel : g_ctxAlloc[gpuInstance][ctxIdx].hChannel;
    hPhysBuf = (ctxIdx == 0) ? g_grChanCache[gpuInstance].hPhysBuf : g_ctxAlloc[gpuInstance][ctxIdx].hPhysBuf;
    bufGpuVA = (ctxIdx == 0) ? g_grChanCache[gpuInstance].bufGpuVA : g_ctxAlloc[gpuInstance][ctxIdx].bufGpuVA;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pKernelFifo = GPU_GET_KERNEL_FIFO(pGpu);

    /* 1. Same lookup as exec_submit. */
    {
        NvU32 subdevInst;
        /* The objects looked up below are the CONTEXT's, so they are named
         * under the context's own client; only ctx0 is still on the shared
         * ladder's. */
        _eclipse_rm_ctx_handles(gpuInstance, ctxIdx, &hCtxClient, &hCtxDevice);
        (void)hCtxDevice;
        status = serverGetClientUnderLock(&g_resServ, hCtxClient, &pRsClient);
        if (status == NV_OK)
            status = CliGetKernelChannel(pRsClient, hChannel, &pKernelChannel);
        if (status == NV_OK)
            status = memGetByHandle(pRsClient, hPhysBuf, &pBufMemory);
        if (status == NV_OK)
        {
            pBufMemDesc = pBufMemory->pMemDesc;
            subdevInst = gpumgrGetSubDeviceInstanceFromGpu(pGpu);
            pUserdMemDesc = pKernelChannel->pUserdSubDeviceMemDesc[subdevInst];
            if (pBufMemDesc == NULL || pUserdMemDesc == NULL)
                status = NV_ERR_INVALID_STATE;
        }
        nv_printf(0, "[eclipse-rm-trace] exec_fast_prepare ctx%u: lookup -> 0x%x\n", ctxIdx, status);
        if (status != NV_OK) goto done;
    }

    /* 2. Work-submit token: a pure function of (runlist, chId) on every chip
     *    this driver runs on (kfifoGenerateWorkSubmitTokenHal_TU102), so it is
     *    safe to cache for the channel's lifetime. */
    status = kfifoGenerateWorkSubmitToken(pGpu, pKernelFifo, pKernelChannel,
                                          &pOut->workToken, NV_TRUE);
    pOut->runlistId = kchannelGetRunlistId(pKernelChannel);
    nv_printf(0, "[eclipse-rm-trace] exec_fast_prepare ctx%u: token -> 0x%x token=0x%x runlist=%u\n",
              ctxIdx, status, pOut->workToken, pOut->runlistId);
    if (status != NV_OK) goto done;

    /* 3. Persistent CPU mapping of the vidmem USERD through BAR1: exactly the
     *    map memmgrMemBeginTransfer(USE_BAR1) made per submit, kept alive. */
    if (!g_fastMap[ctxIdx].mapped)
    {
        void *pPtr = NULL;
        void *pPriv = NULL;
        status = memdescMapOld(pUserdMemDesc, 0, memdescGetSize(pUserdMemDesc), NV_TRUE,
                               NV_PROTECT_READ_WRITE, &pPtr, &pPriv);
        nv_printf(0, "[eclipse-rm-trace] exec_fast_prepare ctx%u: USERD map -> 0x%x cpu=%p size=%llu\n",
                  ctxIdx, status, pPtr, (unsigned long long)memdescGetSize(pUserdMemDesc));
        if (status != NV_OK || pPtr == NULL)
        {
            if (status == NV_OK) status = NV_ERR_GENERIC;
            goto done;
        }
        g_fastMap[ctxIdx].pUserdMemDesc = pUserdMemDesc;
        g_fastMap[ctxIdx].pUserdCpu = pPtr;
        g_fastMap[ctxIdx].pUserdPriv = pPriv;
        g_fastMap[ctxIdx].mapped = NV_TRUE;
    }
    else if (g_fastMap[ctxIdx].pUserdMemDesc != pUserdMemDesc)
    {
        /* The channel behind this index was rebuilt without a release: the
         * cached window points at freed BAR1. Refuse rather than poke it. */
        nv_printf(0, "[eclipse-rm-trace] exec_fast_prepare ctx%u: stale USERD map (memdesc changed)\n", ctxIdx);
        status = NV_ERR_INVALID_STATE;
        goto done;
    }
    pOut->userdCpu = (NvU64)(NvUPtr)g_fastMap[ctxIdx].pUserdCpu;
    pOut->userdSize = (NvU32)memdescGetSize(pUserdMemDesc);

    /* 4. Physical addresses of the three sysmem pages the submit touches. The
     *    64 KiB buffer is NV01_MEMORY_SYSTEM and NOT physically contiguous, so
     *    each page is resolved on its own (see the fenceSemPhys note above). */
    pOut->fencePbPhys  = memdescGetPhysAddr(pBufMemDesc, AT_CPU, ECLIPSE_FAST_FENCE_PB_OFF);
    pOut->fenceSemPhys = memdescGetPhysAddr(pBufMemDesc, AT_CPU, ECLIPSE_FAST_FENCE_SEM_OFF);
    pOut->gpfifoPhys   = memdescGetPhysAddr(pBufMemDesc, AT_CPU, ECLIPSE_CHAN_GPFIFO_OFF);
    pOut->bufGpuVA     = bufGpuVA;
    pOut->gpfifoEntries = ECLIPSE_CHAN_GPFIFO_ENTRIES;
    pOut->fencePbOff   = ECLIPSE_FAST_FENCE_PB_OFF;
    pOut->fenceSemOff  = ECLIPSE_FAST_FENCE_SEM_OFF;
    pOut->gpfifoOff    = ECLIPSE_CHAN_GPFIFO_OFF;
    pOut->slotBytes    = ECLIPSE_FAST_SLOT_BYTES;

    /* 5. The doorbell: kfifoUpdateUsermodeDoorbell_TU102 is
     *    GPU_VREG_WR32(pGpu, NV_VIRTUAL_FUNCTION_DOORBELL, token), i.e. a BAR0
     *    write at sriovState.virtualRegPhysOffset + NV_VIRTUAL_FUNCTION_DOORBELL
     *    (kbusFlushPcieForBar0Doorbell is the NV_OK stub on pre-Hopper). */
    pOut->doorbellReg = (NvU32)pGpu->sriovState.virtualRegPhysOffset + NV_VIRTUAL_FUNCTION_DOORBELL;

    /* 6. Encoding self-check values. */
    pOut->chkGpEntry0 = DRF_DEF(906F, _GP_ENTRY0, _NO_CONTEXT_SWITCH, _FALSE) |
                        DRF_NUM(906F, _GP_ENTRY0, _GET, NvU64_LO32(ECLIPSE_FAST_CHK_VA) >> 2);
    pOut->chkGpEntry1 = DRF_NUM(906F, _GP_ENTRY1, _GET_HI, NvU64_HI32(ECLIPSE_FAST_CHK_VA)) |
                        DRF_NUM(906F, _GP_ENTRY1, _LENGTH, ECLIPSE_FAST_CHK_LEN / 4) |
                        DRF_DEF(906F, _GP_ENTRY1, _LEVEL, _MAIN);
    pOut->chkSemHdr = ECLIPSE_PUSH_HDR(0, NVC46F_SEM_ADDR_LO, 5);
    pOut->chkSemAddrHi = DRF_NUM(C46F, _SEM_ADDR_HI, _OFFSET, NvU64_HI32(ECLIPSE_FAST_CHK_VA));
    /* RELEASE_WFI_EN: the fence must prove the ENGINE finished the caller's
     * pushes, not merely that the PBDMA fetched them -- see the comment on
     * eclipse_rm_exec_submit_signaled. The Rust encoder mirrors this value. */
    pOut->chkSemExecute = DRF_DEF(C46F, _SEM_EXECUTE, _OPERATION, _RELEASE) |
                          DRF_DEF(C46F, _SEM_EXECUTE, _RELEASE_WFI, _EN) |
                          DRF_DEF(C46F, _SEM_EXECUTE, _PAYLOAD_SIZE, _32BIT) |
                          DRF_DEF(C46F, _SEM_EXECUTE, _RELEASE_TIMESTAMP, _DIS);
    pOut->userdGpGetOff = (NvU32)NV_OFFSETOF(Nvc46fControl, GPGet);
    pOut->userdGpPutOff = (NvU32)NV_OFFSETOF(Nvc46fControl, GPPut);

    status = NV_OK;
    nv_printf(0, "[eclipse-rm-trace] exec_fast_prepare ctx%u: OK doorbell=0x%x ring phys=0x%llx sem phys=0x%llx\n",
              ctxIdx, pOut->doorbellReg, (unsigned long long)pOut->gpfifoPhys,
              (unsigned long long)pOut->fenceSemPhys);

done:
    pOut->status = status;
    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return NV_OK; /* pOut->status carries the verdict */
}

/* Drop the persistent USERD mapping of `ctxIdx` (no-op if none). Must run
 * BEFORE eclipse_rm_ctx_free tears the channel/USERD down, and only once the
 * caller has made sure no direct submit can still be using the window. */
NV_STATUS eclipse_rm_exec_fast_release(NvU32 gpuInstance, NvU32 ctxIdx)
{
    OBJGPU *pGpu;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;

    if (ctxIdx >= ECLIPSE_MAX_CTX)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    if (!g_fastMap[ctxIdx].mapped)
    {
        return NV_OK;
    }
    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return NV_ERR_INVALID_ARGUMENT;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    /* 580.178.04 dropped memdescUnmap's ProcessId argument (it was only ever
     * meaningful for user mappings; this one is Kernel == NV_TRUE). */
    memdescUnmap(g_fastMap[ctxIdx].pUserdMemDesc, NV_TRUE,
                 NV_PTR_TO_NvP64(g_fastMap[ctxIdx].pUserdCpu),
                 NV_PTR_TO_NvP64(g_fastMap[ctxIdx].pUserdPriv));
    nv_printf(0, "[eclipse-rm-trace] exec_fast_release ctx%u: USERD unmapped\n", ctxIdx);
    portMemSet(&g_fastMap[ctxIdx], 0, sizeof(g_fastMap[ctxIdx]));
    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return NV_OK;
}

/*
 * Prime a GL client context's GR/compute golden context. Submits the SAME
 * minimal stream the boot self-test (step18) runs on the compositor's context 0
 * -- a host-semaphore RELEASE, then SET_OBJECT(TURING_COMPUTE_A) on subch 1 and
 * an engine report-semaphore RELEASE through the compute front-end -- on the
 * client CONTEXT's own channel, and waits (bounded) for the ENGINE semaphore.
 *
 * Why: the engine sem lands only once the compute engine has context-switched
 * INTO this channel and loaded its golden context. Context 0 gets this for free
 * at boot (step18), so the compositor's first NVK compute works. A client
 * context never ran it, so NVK's very first compute dispatch triggered a COLD
 * golden-context load that hung the PBDMA INSIDE Mesa's push (observed as GPGet
 * stuck at the caller slot, with no MMU fault and no GR exception -- a clean
 * stall in the context load, not a fault). Running it here, right after the
 * context is scheduled, loads the golden context up front so NVK's push does not
 * have to.
 *
 * Bounded by a short timeout: if the engine never releases we log it and return
 * NV_ERR_TIMEOUT; the caller keeps the context regardless, so this is never
 * worse than before. ctxIdx >= 1 only (ctx 0 is the compositor's, primed by the
 * boot self-test). Same lookup/lock/submit machinery as exec_submit_signaled;
 * the method stream is transcribed from step18 (eclipse_rm_gr_launch stage A+B).
 */
NV_STATUS eclipse_rm_ctx_prime(NvU32 gpuInstance, NvU32 ctxIdx)
{
    OBJGPU *pGpu;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    NvU32 hCtxClient = 0;
    NvU32 hCtxDevice = 0;
    KernelChannel *pKernelChannel = NULL;
    KernelFifo *pKernelFifo;
    MemoryManager *pMemoryManager;
    Memory *pBufMemory = NULL;
    MEMORY_DESCRIPTOR *pBufMemDesc = NULL;
    MEMORY_DESCRIPTOR *pUserdMemDesc = NULL;
    NvU8 *pBufCpu = NULL;
    NvU8 *pUserdCpu = NULL;
    NvU32 userdFlags = TRANSFER_FLAGS_USE_BAR1 |
                       TRANSFER_FLAGS_SHADOW_ALLOC |
                       TRANSFER_FLAGS_SHADOW_INIT_MEM;
    NvU32 hChannel, hPhysBuf;
    NvU64 bufGpuVA;
    NvU32 workToken = 0, runlistId = 0;
    NvBool engLanded = NV_FALSE;
    NvBool grLanded = NV_FALSE;
    NvU32 engVal = 0, grVal = 0, i = 0;
    const NvU32 primeTimeoutMs = ECLIPSE_LAUNCH_POLL_MS;

    if (ctxIdx == 0 || ctxIdx >= ECLIPSE_MAX_CTX)
        return NV_ERR_INVALID_ARGUMENT;
    /* This card's own slot (see eclipse_rm_exec_submit). */
    if (!eclipseLadderSlot(gpuInstance, "ctx_prime"))
        return NV_ERR_INVALID_ARGUMENT;
    if (!g_ctxDone[gpuInstance][ctxIdx])
        return NV_ERR_INVALID_STATE;
    hChannel = g_ctxAlloc[gpuInstance][ctxIdx].hChannel;
    hPhysBuf = g_ctxAlloc[gpuInstance][ctxIdx].hPhysBuf;
    bufGpuVA = g_ctxAlloc[gpuInstance][ctxIdx].bufGpuVA;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pKernelFifo = GPU_GET_KERNEL_FIFO(pGpu);
    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);

    /* 1. Locate the context's channel + ring buffer + USERD. */
    {
        NvU32 subdevInst;
        /* The objects looked up below are the CONTEXT's, so they are named
         * under the context's own client; only ctx0 is still on the shared
         * ladder's. */
        _eclipse_rm_ctx_handles(gpuInstance, ctxIdx, &hCtxClient, &hCtxDevice);
        (void)hCtxDevice;
        status = serverGetClientUnderLock(&g_resServ, hCtxClient, &pRsClient);
        if (status == NV_OK)
            status = CliGetKernelChannel(pRsClient, hChannel, &pKernelChannel);
        if (status == NV_OK)
            status = memGetByHandle(pRsClient, hPhysBuf, &pBufMemory);
        if (status == NV_OK)
        {
            pBufMemDesc = pBufMemory->pMemDesc;
            subdevInst = gpumgrGetSubDeviceInstanceFromGpu(pGpu);
            pUserdMemDesc = pKernelChannel->pUserdSubDeviceMemDesc[subdevInst];
            if (pBufMemDesc == NULL || pUserdMemDesc == NULL)
                status = NV_ERR_INVALID_STATE;
        }
        nv_printf(0, "[eclipse-rm-trace] ctx%u: prime lookup -> 0x%x\n", ctxIdx, status);
        if (status != NV_OK) goto prime_report;
    }

    /* 2. CPU-map ring (sysmem, direct) + USERD (vidmem, via BAR1). */
    pBufCpu = memmgrMemDescBeginTransfer(pMemoryManager, pBufMemDesc, TRANSFER_FLAGS_NONE);
    pUserdCpu = memmgrMemDescBeginTransfer(pMemoryManager, pUserdMemDesc, userdFlags);
    if (pBufCpu == NULL || pUserdCpu == NULL)
    {
        status = NV_ERR_GENERIC;
        nv_printf(0, "[eclipse-rm-trace] ctx%u: prime CPU map failed (buf %s userd %s)\n",
                  ctxIdx, pBufCpu ? "ok" : "NULL", pUserdCpu ? "ok" : "NULL");
        goto prime_report;
    }

    /* 3. Work-submit token. */
    status = kfifoGenerateWorkSubmitToken(pGpu, pKernelFifo, pKernelChannel, &workToken, NV_TRUE);
    runlistId = kchannelGetRunlistId(pKernelChannel);
    if (status != NV_OK)
    {
        nv_printf(0, "[eclipse-rm-trace] ctx%u: prime token -> 0x%x\n", ctxIdx, status);
        goto prime_report;
    }

    /* 4. Author the step18 stream (host sem RELEASE + SET_OBJECT compute +
     *    engine report sem RELEASE), one GP entry, bump GPPut, ring doorbell. */
    {
        volatile NvU32 *pb = (volatile NvU32 *)pBufCpu;
        volatile NvU32 *gp = (volatile NvU32 *)(pBufCpu + ECLIPSE_CHAN_GPFIFO_OFF);
        volatile Nvc46fControl *pUserd = (volatile Nvc46fControl *)pUserdCpu;
        NvU64 semHostVA = bufGpuVA + ECLIPSE_LAUNCH_HOST_SEM_OFF;
        NvU64 semEngVA  = bufGpuVA + ECLIPSE_LAUNCH_ENG_SEM_OFF;
        NvU64 semGrVA   = bufGpuVA + ECLIPSE_LAUNCH_GR_SEM_OFF;
        NvU32 n = 0, put, gpEntry0, gpEntry1;

        pb[ECLIPSE_LAUNCH_HOST_SEM_OFF / 4] = 0;
        pb[ECLIPSE_LAUNCH_ENG_SEM_OFF / 4]  = 0;
        pb[ECLIPSE_LAUNCH_GR_SEM_OFF / 4]   = 0;

        pb[n++] = ECLIPSE_PUSH_HDR(0, NVC46F_SEM_ADDR_LO, 5);
        pb[n++] = NvU64_LO32(semHostVA);
        pb[n++] = DRF_NUM(C46F, _SEM_ADDR_HI, _OFFSET, NvU64_HI32(semHostVA));
        pb[n++] = ECLIPSE_LAUNCH_HOST_PAYLOAD;
        pb[n++] = 0; /* PAYLOAD_HI */
        pb[n++] = DRF_DEF(C46F, _SEM_EXECUTE, _OPERATION, _RELEASE) |
                  DRF_DEF(C46F, _SEM_EXECUTE, _RELEASE_WFI, _DIS) |
                  DRF_DEF(C46F, _SEM_EXECUTE, _PAYLOAD_SIZE, _32BIT) |
                  DRF_DEF(C46F, _SEM_EXECUTE, _RELEASE_TIMESTAMP, _DIS);

        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC46F_SET_OBJECT, 1);
        pb[n++] = TURING_COMPUTE_A;
        pb[n++] = ECLIPSE_PUSH_HDR(1, NVC5C0_SET_REPORT_SEMAPHORE_A, 4);
        pb[n++] = DRF_NUM(C5C0, _SET_REPORT_SEMAPHORE_A, _OFFSET_UPPER, NvU64_HI32(semEngVA));
        pb[n++] = NvU64_LO32(semEngVA);
        pb[n++] = ECLIPSE_LAUNCH_ENG_PAYLOAD;
        pb[n++] = DRF_DEF(C5C0, _SET_REPORT_SEMAPHORE_D, _OPERATION, _RELEASE) |
                  DRF_DEF(C5C0, _SET_REPORT_SEMAPHORE_D, _STRUCTURE_SIZE, _ONE_WORD);

        /* Stage 2: GRAPHICS golden context. A real-RTX dmesg showed a client
         * whose COMPUTE prime succeeded and whose first 3D draw still hung
         * FECS mid-RESTORE (CTXSW_STATUS=0x2 MAILBOX0=0x4 PRIV_ERR=0, GR
         * idle, PBDMA drained): the compute golden context does not exercise
         * the graphics half of the context image, so Mesa's very first
         * SET_OBJECT(TURING_A) still triggered the cold graphics ctx-switch
         * -- and that is where it wedges. Load it HERE instead, on the same
         * kernel-authored stream, subchannel 0 (the 3D subchannel, exactly
         * what NVK's first push does), with its own report semaphore so the
         * poll below proves the GRAPHICS engine context-switched in. If this
         * stage times out, the failure happens at CHANNEL_ALLOC time under a
         * bounded, logged, recoverable prime instead of inside the client's
         * first draw. */
        if (g_ctx3dObj[gpuInstance][ctxIdx] == 0)
        {
            nv_printf(0, "[eclipse-rm-trace] ctx%u: prime ABORT -- no TURING_A object "
                      "(g_ctx3dObj=0); refusing to emit SET_OBJECT(3D) that would hang FECS\n",
                      ctxIdx);
            status = NV_ERR_INVALID_STATE;
            goto prime_report;
        }
        pb[n++] = ECLIPSE_PUSH_HDR(0, NVC46F_SET_OBJECT, 1);
        pb[n++] = TURING_A;
        pb[n++] = ECLIPSE_PUSH_HDR(0, NVC597_SET_REPORT_SEMAPHORE_A, 4);
        pb[n++] = DRF_NUM(C597, _SET_REPORT_SEMAPHORE_A, _OFFSET_UPPER, NvU64_HI32(semGrVA));
        pb[n++] = NvU64_LO32(semGrVA);
        pb[n++] = ECLIPSE_LAUNCH_GR_PAYLOAD;
        pb[n++] = DRF_DEF(C597, _SET_REPORT_SEMAPHORE_D, _OPERATION, _RELEASE) |
                  DRF_DEF(C597, _SET_REPORT_SEMAPHORE_D, _STRUCTURE_SIZE, _ONE_WORD);

        put = pUserd->GPPut % ECLIPSE_CHAN_GPFIFO_ENTRIES;
        gpEntry0 = DRF_DEF(906F, _GP_ENTRY0, _NO_CONTEXT_SWITCH, _FALSE) |
                   DRF_NUM(906F, _GP_ENTRY0, _GET, NvU64_LO32(bufGpuVA) >> 2);
        gpEntry1 = DRF_NUM(906F, _GP_ENTRY1, _GET_HI, NvU64_HI32(bufGpuVA)) |
                   DRF_NUM(906F, _GP_ENTRY1, _LENGTH, n) |
                   DRF_DEF(906F, _GP_ENTRY1, _LEVEL, _MAIN);
        gp[put * 2 + 0] = gpEntry0;
        gp[put * 2 + 1] = gpEntry1;
        osFlushCpuWriteCombineBuffer();

        pUserd->GPPut = (put + 1) % ECLIPSE_CHAN_GPFIFO_ENTRIES;
        osFlushCpuWriteCombineBuffer();

        status = kbusFlushPcieForBar0Doorbell_HAL(pGpu, GPU_GET_KERNEL_BUS(pGpu));
        if (status == NV_OK)
            status = kfifoUpdateUsermodeDoorbell_HAL(pGpu, pKernelFifo,
                                                     workToken);
        nv_printf(0, "[eclipse-rm-trace] ctx%u: prime submit (%u dw, GPPut=%u) -> 0x%x\n",
                  ctxIdx, n, (put + 1) % ECLIPSE_CHAN_GPFIFO_ENTRIES, status);
        if (status != NV_OK) goto prime_report;
    }

    /* 5. Poll BOTH engine semaphores. The compute one lands after the compute
     *    engine context-switched in (compute golden context loaded); the
     *    graphics one lands only after the 3D class context-switched in too --
     *    the stage whose absence let Mesa's first draw hit the cold graphics
     *    ctx-switch and hang FECS mid-RESTORE. Each gets its own full window
     *    (a cold graphics load is the expensive one). */
    {
        volatile NvU32 *pEngSem = (volatile NvU32 *)(pBufCpu + ECLIPSE_LAUNCH_ENG_SEM_OFF);
        volatile NvU32 *pGrSem  = (volatile NvU32 *)(pBufCpu + ECLIPSE_LAUNCH_GR_SEM_OFF);
        for (i = 0; i < primeTimeoutMs; i++)
        {
            if (*pEngSem == ECLIPSE_LAUNCH_ENG_PAYLOAD)
            {
                engLanded = NV_TRUE;
                break;
            }
            os_delay_us(1000);
        }
        engVal = *pEngSem;
        nv_printf(0, "[eclipse-rm-trace] ctx%u: prime eng sem %s (val=%#x expected=%#x @%u ms)\n",
                  ctxIdx, engLanded ? "OK -- compute golden context loaded" : "TIMEOUT",
                  engVal, ECLIPSE_LAUNCH_ENG_PAYLOAD, i);
        for (i = 0; i < primeTimeoutMs; i++)
        {
            if (*pGrSem == ECLIPSE_LAUNCH_GR_PAYLOAD)
            {
                grLanded = NV_TRUE;
                break;
            }
            os_delay_us(1000);
        }
        grVal = *pGrSem;
        nv_printf(0, "[eclipse-rm-trace] ctx%u: prime 3D sem %s (val=%#x expected=%#x @%u ms)\n",
                  ctxIdx, grLanded ? "OK -- GRAPHICS golden context loaded" : "TIMEOUT",
                  grVal, ECLIPSE_LAUNCH_GR_PAYLOAD, i);
    }
    status = (engLanded && grLanded) ? NV_OK : NV_ERR_TIMEOUT;

prime_report:
    if (pBufCpu != NULL)
        memmgrMemDescEndTransfer(pMemoryManager, pBufMemDesc, TRANSFER_FLAGS_NONE);
    if (pUserdCpu != NULL)
        memmgrMemDescEndTransfer(pMemoryManager, pUserdMemDesc, userdFlags);

    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/* ===================== HARDWARE CURSOR (NVDisplay) =====================
 *
 * Real display-engine cursor plane -- the cursor Linux uses: the DISPLAY
 * HARDWARE composites the pointer over the scanned-out frame, so a cursor
 * move is one PIO register write instead of a CPU erase+blend into the
 * (PCIe-mapped) framebuffer. Three objects on top of the existing step-16
 * client/device and the NV04_DISPLAY_COMMON already used for EDID:
 *
 *   NVC570 (display parent)  -> owns the display channels
 *   NVC57D (core channel)    -> DMA channel; programs the cursor SURFACE
 *                               (ctxdma + format/size/enable) + UPDATE
 *   NVC57A (cursor imm PIO)  -> position: SET_CURSOR_HOT_SPOT_POINT_OUT
 *
 * UNCHARTED on this stack: the head was lit by the UEFI GOP, not by us, and
 * earlier display-engine experiments wedged scanout (see nvidia.rs). So this
 * is strictly OPT-IN from the kernel cmdline (nvidia.hwcursor) and every
 * stage reports its own NV_STATUS -- any failure leaves the proven software
 * cursor in charge and the desktop no worse. Bring-up iterates via dmesg
 * exactly like the compute ladder (steps 14..19) did.
 */

typedef volatile struct
{
    NvV32 Put; /* byte offset into the pushbuffer, written by us   */
    NvV32 Get; /* byte offset, advanced by the display FE on fetch */
} EclipseDispDmaControl;

typedef struct EclipseHwCursorInit
{
    NvU32 dispStatus;     /* NVC570 alloc                          */
    NvU32 pbMemStatus;    /* core pushbuffer sysmem                */
    NvU32 pbDmaStatus;    /* ctxdma over the pushbuffer            */
    NvU32 notMemStatus;   /* error notifier sysmem                 */
    NvU32 notDmaStatus;   /* ctxdma over the notifier              */
    NvU32 coreStatus;     /* NVC57D core channel alloc             */
    NvU32 coreMapStatus;  /* CPU map of the pushbuffer             */
    NvU32 cursMemStatus;  /* cursor surface vidmem                 */
    NvU32 cursDmaStatus;  /* ctxdma over the cursor surface        */
    NvU32 cursChanStatus; /* NVC57A cursor imm channel alloc       */
    NvU32 numHeads;       /* as reported by the NVC570 alloc       */
} EclipseHwCursorInit;

#define ECLIPSE_HWCUR_PB_SIZE   4096
#define ECLIPSE_HWCUR_SURF_SIZE 65536 /* 64x64 ARGB = 16K; page-rounded */
#define ECLIPSE_HWCUR_DIM       64

typedef struct EclipseHwCurState
{
    NvU32 hDisp;
    NvU32 hPbMem;
    NvU32 hPbDma;
    NvU32 hNotMem;
    NvU32 hNotDma;
    NvU32 hCore;
    NvU32 hCursMem;
    NvU32 hCursDma;
    NvU32 hCursChan;
    volatile EclipseDispDmaControl *pCoreCtl;
    volatile NvU32 *pCursCtl; /* NVC57A PIO region */
    NvU8  *pPbCpu;
    NvU32  pbPut;             /* byte offset of next method write */
    NvU32  head;
    NvBool ready;
} EclipseHwCurState;

/* One display-engine ladder per GPU, as nvkms keeps one NVDevEvoRec per
 * device: two cards each drive their own core channel, cursor and window.
 * This was a single struct, so the second card's bring-up found the first
 * card's `ready` and drove the first card's channels. */
static EclipseHwCurState g_hwcurAll[ECLIPSE_MAX_GPUS];

static EclipseHwCurState *hwcur_of(NvU32 gpuInstance)
{
    return (gpuInstance < ECLIPSE_MAX_GPUS) ? &g_hwcurAll[gpuInstance] : NULL;
}

/* Append one method (header + args) to the core pushbuffer, wrapping with a
 * JUMP when fewer than 64 B remain. Caller kicks with hwcur_core_kick. */
static void hwcur_core_method(EclipseHwCurState *hc, NvU32 method, const NvU32 *args, NvU32 count)
{
    volatile NvU32 *pb;
    NvU32 i;
    if ((hc->pbPut + 4 * (count + 2)) > (ECLIPSE_HWCUR_PB_SIZE - 8))
    {
        /* JUMP back to offset 0. */
        pb = (volatile NvU32 *)(hc->pPbCpu + hc->pbPut);
        pb[0] = DRF_DEF(C37D, _DMA, _OPCODE, _JUMP) |
                DRF_NUM(C37D, _DMA, _METHOD_OFFSET, 0);
        hc->pbPut = 0;
    }
    pb = (volatile NvU32 *)(hc->pPbCpu + hc->pbPut);
    pb[0] = DRF_DEF(C37D, _DMA, _OPCODE, _METHOD) |
            DRF_NUM(C37D, _DMA, _METHOD_COUNT, count) |
            DRF_NUM(C37D, _DMA, _METHOD_OFFSET, method >> 2);
    for (i = 0; i < count; i++)
        pb[1 + i] = args[i];
    hc->pbPut += 4 * (count + 1);
}

/* Ring the core channel (Put = new byte offset) and wait for the display FE
 * to fetch everything (Get catches up). Bounded; a timeout is reported, not
 * spun on forever. */
static NV_STATUS hwcur_core_kick(EclipseHwCurState *hc, NvU32 timeoutMs)
{
    NvU32 i;
    osFlushCpuWriteCombineBuffer();
    hc->pCoreCtl->Put = hc->pbPut;
    osFlushCpuWriteCombineBuffer();
    for (i = 0; i < timeoutMs; i++)
    {
        if (hc->pCoreCtl->Get == hc->pbPut)
            return NV_OK;
        os_delay_us(1000);
    }
    nv_printf(0, "[eclipse-rm-trace] hwcursor: core kick TIMEOUT Get=%u Put=%u\n",
              hc->pCoreCtl->Get, hc->pbPut);
    return NV_ERR_TIMEOUT;
}

/* Build the whole ladder. Any stage failing leaves its NV_STATUS in pOut and
 * the software cursor stays in charge (hc->ready never set). */
NV_STATUS eclipse_rm_hwcursor_init(NvU32 gpuInstance, NvU32 head, EclipseHwCursorInit *pOut)
{
    EclipseHwCurState *hc = hwcur_of(gpuInstance);
    OBJGPU *pGpu;
    RM_API *pRmApi;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    MemoryManager *pMemoryManager;
    Memory *pPbMemory = NULL;

    if (pOut == NULL || hc == NULL)
        return NV_ERR_INVALID_ARGUMENT;
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->dispStatus = pOut->pbMemStatus = pOut->pbDmaStatus = 0xFFFFFFFF;
    pOut->notMemStatus = pOut->notDmaStatus = pOut->coreStatus = 0xFFFFFFFF;
    pOut->coreMapStatus = pOut->cursMemStatus = pOut->cursDmaStatus = 0xFFFFFFFF;
    pOut->cursChanStatus = 0xFFFFFFFF;

    if (hc->ready)
        return NV_OK; /* idempotent */
    if (!g_grAllocDone[gpuInstance])
        return NV_ERR_INVALID_STATE; /* needs the step-16 client/device */

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pRmApi = rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL);
    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);
    status = serverGetClientUnderLock(&g_resServ, g_grAllocCache[gpuInstance].hClient, &pRsClient);
    if (status != NV_OK)
        goto unlock;
    hc->head = head;

    /* 1. NVC570 display parent under the shared device. */
    {
        NVC570_ALLOCATION_PARAMETERS params;
        portMemSet(&params, 0, sizeof(params));
        status = clientGenResourceHandle(pRsClient, &hc->hDisp);
        if (status != NV_OK) goto unlock;
        pOut->dispStatus = pRmApi->AllocWithHandle(pRmApi, g_grAllocCache[gpuInstance].hClient,
                                                   g_grAllocCache[gpuInstance].hDevice, hc->hDisp,
                                                   NVC570_DISPLAY, &params, sizeof(params));
        pOut->numHeads = params.numHeads;
        nv_printf(0, "[eclipse-rm-trace] hwcursor: NVC570 -> 0x%x hDisp=0x%x heads=%u sors=%u\n",
                  pOut->dispStatus, hc->hDisp, params.numHeads, params.numSors);
        if (pOut->dispStatus != NV_OK) goto unlock;
    }

    /* 2. Core pushbuffer: 4 KiB sysmem + a ctxdma over it. */
    {
        NV_MEMORY_ALLOCATION_PARAMS mp;
        NV_CONTEXT_DMA_ALLOCATION_PARAMS dp;
        portMemSet(&mp, 0, sizeof(mp));
        mp.owner = HEAP_OWNER_RM_CLIENT_GENERIC;
        mp.type = NVOS32_TYPE_IMAGE;
        mp.size = ECLIPSE_HWCUR_PB_SIZE;
        mp.attr = DRF_DEF(OS32, _ATTR, _LOCATION, _PCI) |
                  DRF_DEF(OS32, _ATTR, _PHYSICALITY, _CONTIGUOUS) |
                  DRF_DEF(OS32, _ATTR, _COHERENCY, _CACHED);
        mp.attr2 = NVOS32_ATTR2_NONE;
        status = clientGenResourceHandle(pRsClient, &hc->hPbMem);
        if (status != NV_OK) goto unlock;
        pOut->pbMemStatus = pRmApi->AllocWithHandle(pRmApi, g_grAllocCache[gpuInstance].hClient,
                                                    g_grAllocCache[gpuInstance].hDevice, hc->hPbMem,
                                                    NV01_MEMORY_SYSTEM, &mp, sizeof(mp));
        nv_printf(0, "[eclipse-rm-trace] hwcursor: pb sysmem -> 0x%x hPbMem=0x%x\n",
                  pOut->pbMemStatus, hc->hPbMem);
        if (pOut->pbMemStatus != NV_OK) goto unlock;

        portMemSet(&dp, 0, sizeof(dp));
        dp.hMemory = hc->hPbMem;
        dp.offset = 0;
        dp.limit = ECLIPSE_HWCUR_PB_SIZE - 1;
        status = clientGenResourceHandle(pRsClient, &hc->hPbDma);
        if (status != NV_OK) goto unlock;
        pOut->pbDmaStatus = pRmApi->AllocWithHandle(pRmApi, g_grAllocCache[gpuInstance].hClient,
                                                    g_grAllocCache[gpuInstance].hDevice, hc->hPbDma,
                                                    NV01_CONTEXT_DMA, &dp, sizeof(dp));
        nv_printf(0, "[eclipse-rm-trace] hwcursor: pb ctxdma -> 0x%x hPbDma=0x%x\n",
                  pOut->pbDmaStatus, hc->hPbDma);
        if (pOut->pbDmaStatus != NV_OK) goto unlock;
    }

    /* 3. Error notifier: 4 KiB sysmem + ctxdma (RM writes channel errors). */
    {
        NV_MEMORY_ALLOCATION_PARAMS mp;
        NV_CONTEXT_DMA_ALLOCATION_PARAMS dp;
        portMemSet(&mp, 0, sizeof(mp));
        mp.owner = HEAP_OWNER_RM_CLIENT_GENERIC;
        mp.type = NVOS32_TYPE_IMAGE;
        mp.size = 4096;
        mp.attr = DRF_DEF(OS32, _ATTR, _LOCATION, _PCI) |
                  DRF_DEF(OS32, _ATTR, _PHYSICALITY, _CONTIGUOUS) |
                  DRF_DEF(OS32, _ATTR, _COHERENCY, _CACHED);
        mp.attr2 = NVOS32_ATTR2_NONE;
        status = clientGenResourceHandle(pRsClient, &hc->hNotMem);
        if (status != NV_OK) goto unlock;
        pOut->notMemStatus = pRmApi->AllocWithHandle(pRmApi, g_grAllocCache[gpuInstance].hClient,
                                                     g_grAllocCache[gpuInstance].hDevice, hc->hNotMem,
                                                     NV01_MEMORY_SYSTEM, &mp, sizeof(mp));
        if (pOut->notMemStatus != NV_OK)
        {
            nv_printf(0, "[eclipse-rm-trace] hwcursor: notifier sysmem -> 0x%x\n", pOut->notMemStatus);
            goto unlock;
        }
        portMemSet(&dp, 0, sizeof(dp));
        dp.hMemory = hc->hNotMem;
        dp.offset = 0;
        dp.limit = 4095;
        status = clientGenResourceHandle(pRsClient, &hc->hNotDma);
        if (status != NV_OK) goto unlock;
        pOut->notDmaStatus = pRmApi->AllocWithHandle(pRmApi, g_grAllocCache[gpuInstance].hClient,
                                                     g_grAllocCache[gpuInstance].hDevice, hc->hNotDma,
                                                     NV01_CONTEXT_DMA, &dp, sizeof(dp));
        nv_printf(0, "[eclipse-rm-trace] hwcursor: notifier -> mem 0x%x ctxdma 0x%x\n",
                  pOut->notMemStatus, pOut->notDmaStatus);
        if (pOut->notDmaStatus != NV_OK) goto unlock;
    }

    /* 4. NVC57D core channel (instance 0). pControl comes back as the kernel
     *    VA of the Put/Get pair. */
    {
        NV50VAIO_CHANNELDMA_ALLOCATION_PARAMETERS cp;
        portMemSet(&cp, 0, sizeof(cp));
        cp.channelInstance = 0;
        cp.hObjectBuffer = hc->hPbDma;
        cp.hObjectNotify = hc->hNotDma;
        cp.offset = 0;
        cp.channelPBSize = PB_SIZE_4KB;
        cp.subDeviceId = 1; /* one-hot: subdevice 0 */
        status = clientGenResourceHandle(pRsClient, &hc->hCore);
        if (status != NV_OK) goto unlock;
        pOut->coreStatus = pRmApi->AllocWithHandle(pRmApi, g_grAllocCache[gpuInstance].hClient,
                                                   hc->hDisp, hc->hCore,
                                                   NVC57D_CORE_CHANNEL_DMA, &cp, sizeof(cp));
        hc->pCoreCtl = (volatile EclipseDispDmaControl *)(NvUPtr)cp.pControl;
        nv_printf(0, "[eclipse-rm-trace] hwcursor: NVC57D core -> 0x%x hCore=0x%x pControl=0x%llx\n",
                  pOut->coreStatus, hc->hCore, (NvU64)(NvUPtr)cp.pControl);
        if (pOut->coreStatus != NV_OK || hc->pCoreCtl == NULL) goto unlock;
    }

    /* 5. CPU map of the pushbuffer (sysmem, direct). */
    {
        status = memGetByHandle(pRsClient, hc->hPbMem, &pPbMemory);
        if (status == NV_OK && pPbMemory->pMemDesc != NULL)
        {
            hc->pPbCpu = memmgrMemDescBeginTransfer(pMemoryManager,
                                                        pPbMemory->pMemDesc,
                                                        TRANSFER_FLAGS_NONE);
        }
        pOut->coreMapStatus = (hc->pPbCpu != NULL) ? NV_OK : NV_ERR_GENERIC;
        nv_printf(0, "[eclipse-rm-trace] hwcursor: pb CPU map -> 0x%x\n", pOut->coreMapStatus);
        if (pOut->coreMapStatus != NV_OK) goto unlock;
        /* Deliberately no EndTransfer: this map is a boot-lifetime singleton,
         * same policy as the bring-up caches. */
    }

    /* 6. Cursor surface: 64 KiB contiguous vidmem + ctxdma. */
    {
        NV_MEMORY_ALLOCATION_PARAMS mp;
        NV_CONTEXT_DMA_ALLOCATION_PARAMS dp;
        portMemSet(&mp, 0, sizeof(mp));
        mp.owner = HEAP_OWNER_RM_CLIENT_GENERIC;
        mp.type = NVOS32_TYPE_IMAGE;
        mp.size = ECLIPSE_HWCUR_SURF_SIZE;
        mp.attr = DRF_DEF(OS32, _ATTR, _LOCATION, _VIDMEM) |
                  DRF_DEF(OS32, _ATTR, _PHYSICALITY, _CONTIGUOUS) |
                  DRF_DEF(OS32, _ATTR, _ALLOCATE_FROM_RESERVED_HEAP, _YES);
        mp.flags = NVOS32_ALLOC_FLAGS_PERSISTENT_VIDMEM;
        mp.internalflags = NVOS32_ALLOC_INTERNAL_FLAGS_SKIP_SCRUB;
        status = clientGenResourceHandle(pRsClient, &hc->hCursMem);
        if (status != NV_OK) goto unlock;
        pOut->cursMemStatus = pRmApi->AllocWithHandle(pRmApi, g_grAllocCache[gpuInstance].hClient,
                                                      g_grAllocCache[gpuInstance].hDevice, hc->hCursMem,
                                                      NV01_MEMORY_LOCAL_USER, &mp, sizeof(mp));
        nv_printf(0, "[eclipse-rm-trace] hwcursor: cursor vidmem -> 0x%x hCursMem=0x%x\n",
                  pOut->cursMemStatus, hc->hCursMem);
        if (pOut->cursMemStatus != NV_OK) goto unlock;

        portMemSet(&dp, 0, sizeof(dp));
        dp.hMemory = hc->hCursMem;
        dp.offset = 0;
        dp.limit = ECLIPSE_HWCUR_SURF_SIZE - 1;
        status = clientGenResourceHandle(pRsClient, &hc->hCursDma);
        if (status != NV_OK) goto unlock;
        pOut->cursDmaStatus = pRmApi->AllocWithHandle(pRmApi, g_grAllocCache[gpuInstance].hClient,
                                                      g_grAllocCache[gpuInstance].hDevice, hc->hCursDma,
                                                      NV01_CONTEXT_DMA, &dp, sizeof(dp));
        nv_printf(0, "[eclipse-rm-trace] hwcursor: cursor ctxdma -> 0x%x hCursDma=0x%x\n",
                  pOut->cursDmaStatus, hc->hCursDma);
        if (pOut->cursDmaStatus != NV_OK) goto unlock;
    }

    /* 7. NVC57A cursor-immediate PIO channel for the head. */
    {
        NV50VAIO_CHANNELPIO_ALLOCATION_PARAMETERS pp;
        portMemSet(&pp, 0, sizeof(pp));
        pp.channelInstance = head;
        pp.hObjectNotify = hc->hNotDma;
        status = clientGenResourceHandle(pRsClient, &hc->hCursChan);
        if (status != NV_OK) goto unlock;
        pOut->cursChanStatus = pRmApi->AllocWithHandle(pRmApi, g_grAllocCache[gpuInstance].hClient,
                                                       hc->hDisp, hc->hCursChan,
                                                       NVC57A_CURSOR_IMM_CHANNEL_PIO,
                                                       &pp, sizeof(pp));
        hc->pCursCtl = (volatile NvU32 *)(NvUPtr)pp.pControl;
        nv_printf(0, "[eclipse-rm-trace] hwcursor: NVC57A head %u -> 0x%x hCursChan=0x%x pControl=0x%llx\n",
                  head, pOut->cursChanStatus, hc->hCursChan, (NvU64)(NvUPtr)pp.pControl);
        if (pOut->cursChanStatus != NV_OK || hc->pCursCtl == NULL) goto unlock;
    }

    hc->pbPut = 0;
    hc->ready = NV_TRUE;
    nv_printf(0, "[eclipse-rm-trace] hwcursor: READY (head %u)\n", head);

unlock:
    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return hc->ready ? NV_OK : NV_ERR_GENERIC;
}

/* Upload a premultiplied-ARGB image (w x h <= 64x64) into the cursor surface
 * and program+enable the cursor on the head through the core channel. */
NV_STATUS eclipse_rm_hwcursor_image(NvU32 gpuInstance, const NvU32 *pArgb,
                                    NvU32 w, NvU32 h)
{
    EclipseHwCurState *hc = hwcur_of(gpuInstance);
    OBJGPU *pGpu;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    MemoryManager *pMemoryManager;
    Memory *pMem = NULL;
    NvU8 *pDst = NULL;
    NvU32 xferFlags = TRANSFER_FLAGS_USE_BAR1 |
                      TRANSFER_FLAGS_SHADOW_ALLOC |
                      TRANSFER_FLAGS_SHADOW_INIT_MEM;
    NvU32 row, col;

    if (hc == NULL || !hc->ready)
        return NV_ERR_INVALID_STATE;
    if (pArgb == NULL || w == 0 || h == 0 || w > ECLIPSE_HWCUR_DIM || h > ECLIPSE_HWCUR_DIM)
        return NV_ERR_INVALID_ARGUMENT;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return NV_ERR_INVALID_ARGUMENT;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);
    status = serverGetClientUnderLock(&g_resServ, g_grAllocCache[gpuInstance].hClient, &pRsClient);
    if (status == NV_OK)
        status = memGetByHandle(pRsClient, hc->hCursMem, &pMem);
    if (status == NV_OK && pMem->pMemDesc != NULL)
        pDst = memmgrMemDescBeginTransfer(pMemoryManager, pMem->pMemDesc, xferFlags);
    if (pDst == NULL)
    {
        nv_printf(0, "[eclipse-rm-trace] hwcursor: image map failed (0x%x)\n", status);
        status = (status == NV_OK) ? NV_ERR_GENERIC : status;
        goto out;
    }
    /* 64x64 tightly packed A8R8G8B8; zero-fill outside the incoming image. */
    for (row = 0; row < ECLIPSE_HWCUR_DIM; row++)
    {
        NvU32 *dst = (NvU32 *)(pDst + (NvU64)row * ECLIPSE_HWCUR_DIM * 4);
        for (col = 0; col < ECLIPSE_HWCUR_DIM; col++)
        {
            dst[col] = (row < h && col < w) ? pArgb[row * w + col] : 0;
        }
    }
    memmgrMemDescEndTransfer(pMemoryManager, pMem->pMemDesc, xferFlags);

    /* Program the head: surface ctxdma + offset, control (enable, ARGB,
     * 64x64), premultiplied-alpha blend, then UPDATE. */
    {
        NvU32 v;
        NvU32 head = hc->head;
        v = hc->hCursDma;
        hwcur_core_method(hc, NVC57D_HEAD_SET_CONTEXT_DMA_CURSOR(head, 0), &v, 1);
        v = 0;
        hwcur_core_method(hc, NVC57D_HEAD_SET_OFFSET_CURSOR(head, 0), &v, 1);
        v = DRF_DEF(C57D, _HEAD_SET_CONTROL_CURSOR, _ENABLE, _ENABLE) |
            DRF_DEF(C57D, _HEAD_SET_CONTROL_CURSOR, _FORMAT, _A8R8G8B8) |
            DRF_DEF(C57D, _HEAD_SET_CONTROL_CURSOR, _SIZE, _W64_H64) |
            DRF_NUM(C57D, _HEAD_SET_CONTROL_CURSOR, _HOT_SPOT_X, 0) |
            DRF_NUM(C57D, _HEAD_SET_CONTROL_CURSOR, _HOT_SPOT_Y, 0);
        hwcur_core_method(hc, NVC57D_HEAD_SET_CONTROL_CURSOR(head), &v, 1);
        v = DRF_NUM(C57D, _HEAD_SET_CONTROL_CURSOR_COMPOSITION, _K1, 255) |
            DRF_DEF(C57D, _HEAD_SET_CONTROL_CURSOR_COMPOSITION,
                    _CURSOR_COLOR_FACTOR_SELECT, _K1) |
            DRF_DEF(C57D, _HEAD_SET_CONTROL_CURSOR_COMPOSITION,
                    _VIEWPORT_COLOR_FACTOR_SELECT, _NEG_K1_TIMES_SRC) |
            DRF_DEF(C57D, _HEAD_SET_CONTROL_CURSOR_COMPOSITION, _MODE, _BLEND);
        hwcur_core_method(hc, NVC57D_HEAD_SET_CONTROL_CURSOR_COMPOSITION(head), &v, 1);
        v = 0;
        hwcur_core_method(hc, NVC57D_UPDATE, &v, 1);
        status = hwcur_core_kick(hc, 200);
        nv_printf(0, "[eclipse-rm-trace] hwcursor: image %ux%u programmed -> 0x%x\n",
                  w, h, status);
    }

out:
    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/* CPU-write `len` bytes at `offset` into memory object hMemory of client
 * hClient, through the same BAR1 transfer eclipse_rm_hwcursor_image uses.
 * For a kernel client's small surfaces (nvkms's cursor image: see
 * eclipse_kms_cursor_surface), which no CPU mapping is kept for. */
NV_STATUS eclipse_rm_write_memory(NvU32 hClient, NvU32 hMemory, NvU64 offset,
                                  const void *pSrc, NvU64 len)
{
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    Memory *pMem = NULL;
    NvU8 *pDst = NULL;
    NvU32 xferFlags = TRANSFER_FLAGS_USE_BAR1 |
                      TRANSFER_FLAGS_SHADOW_ALLOC |
                      TRANSFER_FLAGS_SHADOW_INIT_MEM;

    if (pSrc == NULL || len == 0)
        return NV_ERR_INVALID_ARGUMENT;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = serverGetClientUnderLock(&g_resServ, hClient, &pRsClient);
    if (status == NV_OK)
        status = memGetByHandle(pRsClient, hMemory, &pMem);
    if (status == NV_OK && (pMem->pMemDesc == NULL || pMem->pMemDesc->pGpu == NULL ||
                            offset + len > memdescGetSize(pMem->pMemDesc)))
        status = NV_ERR_INVALID_ARGUMENT;
    if (status == NV_OK)
    {
        MemoryManager *pMemoryManager = GPU_GET_MEMORY_MANAGER(pMem->pMemDesc->pGpu);

        pDst = memmgrMemDescBeginTransfer(pMemoryManager, pMem->pMemDesc, xferFlags);
        if (pDst == NULL)
        {
            status = NV_ERR_GENERIC;
        }
        else
        {
            portMemCopy(pDst + offset, len, pSrc, len);
            memmgrMemDescEndTransfer(pMemoryManager, pMem->pMemDesc, xferFlags);
        }
    }
    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/* Wait for one free method slot in the NVC57A PIO FIFO (Free at 0x8, count
 * in 5:0). Free is only ever 0 while the display FE is consuming a previous
 * method, so the first read succeeds in the steady state and the poll is
 * pure timeout insurance (nvkms WaitForFreeSpace, nvkms-cursor3.c). */
static void hwcur_pio_wait_free(EclipseHwCurState *hc)
{
    static NvBool warned = NV_FALSE;
    NvU32 i;
    for (i = 0; i < 10000; i++)
    {
        if ((hc->pCursCtl[NVC57A_FREE / 4] & 0x3F) != 0)
            return;
        os_delay_us(1);
    }
    /* One-shot: this fires per pointer event when the FE is wedged, and an
     * unbounded synchronous klog on the input path is its own outage. */
    if (!warned)
    {
        warned = NV_TRUE;
        nv_printf(0, "[eclipse-rm-trace] hwcursor: PIO Free poll timed out\n");
    }
}

/* Move the cursor: pure PIO into the NVC57A control region -- no RM entry,
 * no locks, microseconds. THE point of the hardware cursor.
 *
 * Mirrors nvkms MoveCursorC3 (nvkms-cursor3.c, shared by C37A..CA7A): one
 * free slot before EACH write, then POINT_OUT + UPDATE with RELEASE_ELV
 * *FALSE*. The first cut set RELEASE_ELV_TRUE on every move, which tied
 * each update to the loadV (vblank) state promotion: the FE sat on the
 * pending update for up to a frame, the few-deep PIO FIFO backed up, and
 * every mouse event burned the whole Free poll -- the pointer was paced to
 * the refresh rate and felt sluggish. Releasing ELV belongs to the modeset
 * interlock dance (nvkms ReleaseElvC3), never to a move. */
NV_STATUS eclipse_rm_hwcursor_move(NvU32 gpuInstance, NvS32 x, NvS32 y)
{
    EclipseHwCurState *hc = hwcur_of(gpuInstance);
    if (hc == NULL || !hc->ready || hc->pCursCtl == NULL)
        return NV_ERR_INVALID_STATE;
    hwcur_pio_wait_free(hc);
    hc->pCursCtl[NVC57A_SET_CURSOR_HOT_SPOT_POINT_OUT(0) / 4] =
        ((NvU32)(NvU16)(NvS16)y << 16) | (NvU32)(NvU16)(NvS16)x;
    hwcur_pio_wait_free(hc);
    hc->pCursCtl[NVC57A_UPDATE / 4] =
        DRF_DEF(C57A, _UPDATE, _FLIP_LOCK_PIN, _LOCK_PIN_NONE);
    return NV_OK;
}

/* Disable the cursor plane (core channel) -- used when userspace hides it. */
NV_STATUS eclipse_rm_hwcursor_hide(NvU32 gpuInstance)
{
    EclipseHwCurState *hc = hwcur_of(gpuInstance);
    NvU32 v;
    NV_STATUS status;
    if (hc == NULL || !hc->ready)
        return NV_ERR_INVALID_STATE;
    v = DRF_DEF(C57D, _HEAD_SET_CONTROL_CURSOR, _ENABLE, _DISABLE);
    hwcur_core_method(hc, NVC57D_HEAD_SET_CONTROL_CURSOR(hc->head), &v, 1);
    v = 0;
    hwcur_core_method(hc, NVC57D_UPDATE, &v, 1);
    status = hwcur_core_kick(hc, 200);
    nv_printf(0, "[eclipse-rm-trace] hwcursor: hide -> 0x%x\n", status);
    return status;
}

/*
 * Map a producer's fence-semaphore into the consumer channel VAS so EXEC can
 * emit a hardware ACQUIRE across contexts (compositor <-> GL client).
 *
 * Same-ctx: return the producer VA unchanged.
 * Cross-ctx: Map the producer's channel sysmem (hPhysBuf) into the consumer's
 * VAS and return base+ECLIPSE_FAST_FENCE_SEM_OFF. Cached per (consumer,
 * producer) for the life of both contexts.
 * (g_peerFenceVa / g_peerFenceHVirt live with the other ctx globals above.)
 *
 * Since each context owns its RM client, the two endpoints of a cross-ctx
 * mapping are usually in DIFFERENT clients, and a client cannot name another
 * client's handle. So the producer's page is first duped into the consumer's
 * client (NvRmDupObject, the same mechanism userspace uses for prime/fd
 * sharing) and the consumer maps its OWN handle. The dup is duped by the
 * kernel on the consumer's behalf, which is what makes it legal without the
 * producer having published a share policy: the two clients are not two
 * processes negotiating, they are two halves of one compositing pipeline the
 * kernel built. Only ctx0 is still on the shared ladder client, so a mapping
 * with ctx0 on both ends needs no dup at all -- that is what the
 * `hConsumerClient == hProducerClient` branch is.
 */
NV_STATUS eclipse_rm_map_peer_fence(
    NvU32 gpuInstance,
    NvU32 consumerCtx,
    NvU32 producerCtx,
    NvU64 producerFenceGpuVa,
    NvU64 *pConsumerVa)
{
    OBJGPU *pGpu;
    RM_API *pRmApi;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    NvU32 hPhys = 0, hVas = 0, hVirt = 0;
    NvU32 hConsumerClient = 0, hConsumerDevice = 0;
    NvU32 hProducerClient = 0, hProducerDevice = 0;
    NvU32 hDupPhys = 0;
    NvU64 mapVa = 0;

    if (pConsumerVa == NULL)
        return NV_ERR_INVALID_ARGUMENT;
    *pConsumerVa = 0;

    if (consumerCtx == producerCtx)
    {
        *pConsumerVa = producerFenceGpuVa;
        return NV_OK;
    }
    if (consumerCtx >= ECLIPSE_MAX_CTX || producerCtx >= ECLIPSE_MAX_CTX)
        return NV_ERR_INVALID_ARGUMENT;
    if (!g_grAllocDone[gpuInstance])
        return NV_ERR_INVALID_STATE;

    if (g_peerFenceVa[gpuInstance][consumerCtx][producerCtx] != 0)
    {
        *pConsumerVa = g_peerFenceVa[gpuInstance][consumerCtx][producerCtx];
        return NV_OK;
    }

    if (producerCtx == 0)
    {
        if (!g_grChanDone[gpuInstance])
            return NV_ERR_INVALID_STATE;
        hPhys = g_grChanCache[gpuInstance].hPhysBuf;
    }
    else
    {
        if (!g_ctxDone[gpuInstance][producerCtx])
            return NV_ERR_INVALID_STATE;
        hPhys = g_ctxAlloc[gpuInstance][producerCtx].hPhysBuf;
    }
    if (consumerCtx == 0)
        hVas = g_grAllocCache[gpuInstance].hVas;
    else
    {
        if (!g_ctxDone[gpuInstance][consumerCtx])
            return NV_ERR_INVALID_STATE;
        hVas = g_ctxAlloc[gpuInstance][consumerCtx].hVas;
    }
    if (hPhys == 0 || hVas == 0)
        return NV_ERR_INVALID_STATE;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return NV_ERR_INVALID_ARGUMENT;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pRmApi = rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL);
    _eclipse_rm_ctx_handles(gpuInstance, consumerCtx, &hConsumerClient, &hConsumerDevice);
    _eclipse_rm_ctx_handles(gpuInstance, producerCtx, &hProducerClient, &hProducerDevice);
    status = serverGetClientUnderLock(&g_resServ, hConsumerClient, &pRsClient);
    if (status != NV_OK)
        goto unlock;

    /* Bring the producer's page into the consumer's client, so there is a
     * handle the consumer can legally name in its own MapDma. The dup is a
     * second reference to the same memory, not a copy: the fence word both
     * ends poll is physically one word. NV04_DUP_HANDLE_FLAGS_NONE keeps the
     * kernel dup privilege the internal RM_API's secInfo carries, which is
     * what lets this happen without a share policy on the producer. */
    if (hConsumerClient != hProducerClient)
    {
        hDupPhys = 0; /* 0 = let the destination client assign the handle */
        status = pRmApi->DupObject(pRmApi, hConsumerClient, hConsumerDevice,
                                   &hDupPhys, hProducerClient, hPhys,
                                   NV04_DUP_HANDLE_FLAGS_NONE);
        nv_printf(0,
                  "[eclipse-rm-trace] map_peer_fence: dup producer hPhys=0x%x "
                  "(client 0x%x) -> 0x%x into consumer client 0x%x as 0x%x\n",
                  hPhys, hProducerClient, status, hConsumerClient, hDupPhys);
        if (status != NV_OK)
            goto unlock;
        hPhys = hDupPhys;
    }

    {
        NV_MEMORY_ALLOCATION_PARAMS params;
        portMemSet(&params, 0, sizeof(params));
        params.owner = HEAP_OWNER_RM_CLIENT_GENERIC;
        params.type = NVOS32_TYPE_IMAGE;
        params.size = ECLIPSE_CHAN_BUF_SIZE;
        params.attr = NVOS32_ATTR_NONE;
        params.attr2 = NVOS32_ATTR2_NONE;
        params.flags = NVOS32_ALLOC_FLAGS_VIRTUAL;
        params.hVASpace = hVas;
        status = clientGenResourceHandle(pRsClient, &hVirt);
        if (status != NV_OK)
            goto free_dup;
        status = pRmApi->AllocWithHandle(pRmApi, hConsumerClient,
                                         hConsumerDevice, hVirt,
                                         NV50_MEMORY_VIRTUAL,
                                         &params, sizeof(params));
        if (status != NV_OK)
            goto free_dup;
    }

    status = eclipseRmApiMapDma(pRmApi, hConsumerClient, hConsumerDevice,
                         hVirt, hPhys, 0, ECLIPSE_CHAN_BUF_SIZE,
                         NV04_MAP_MEMORY_FLAGS_NONE, &mapVa);
    if (status != NV_OK)
    {
        pRmApi->Free(pRmApi, hConsumerClient, hVirt);
        goto free_dup;
    }

    g_peerFenceHVirt[gpuInstance][consumerCtx][producerCtx] = hVirt;
    g_peerFenceDup[gpuInstance][consumerCtx][producerCtx] = hDupPhys;
    g_peerFenceVa[gpuInstance][consumerCtx][producerCtx] = mapVa + ECLIPSE_FAST_FENCE_SEM_OFF;
    *pConsumerVa = g_peerFenceVa[gpuInstance][consumerCtx][producerCtx];
    nv_printf(0,
              "[eclipse-rm-trace] map_peer_fence: consumer=%u producer=%u "
              "-> VA=%llx (mapped producer hPhys=%#x)\n",
              consumerCtx, producerCtx, (unsigned long long)*pConsumerVa, hPhys);
    goto unlock;

free_dup:
    /* The mapping never came up, so the consumer has no reason to keep a
     * reference to the producer's page. Nothing has been recorded yet. */
    if (hDupPhys != 0)
    {
        pRmApi->Free(pRmApi, hConsumerClient, hDupPhys);
    }

unlock:
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * FBMEM offset (AT_GPU) of a GEM_NEW VRAM object -- for scanout/CE present
 * bookkeeping. Pure memdesc query; no BAR touch.
 */
/* Resolves the object through its owning client -- see eclipse_rm_gem_alloc. */
NV_STATUS eclipse_rm_gem_fbmem_offset(NvU32 gpuInstance, NvU32 ctxIdx, NvU32 hMemory,
                                      NvU64 *pOffset)
{
    NvU32 hOwnerClient = 0;
    NvU32 hOwnerDevice = 0;
    OBJGPU *pGpu;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    Memory *pMemory = NULL;
    MEMORY_DESCRIPTOR *pMemDesc = NULL;

    if (pOffset == NULL)
        return NV_ERR_INVALID_ARGUMENT;
    *pOffset = 0;

    if (!g_grAllocDone[gpuInstance] || hMemory == 0)
        return NV_ERR_INVALID_STATE;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return NV_ERR_INVALID_ARGUMENT;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    _eclipse_rm_ctx_handles(gpuInstance, ctxIdx, &hOwnerClient, &hOwnerDevice);
    (void) hOwnerDevice;
    status = serverGetClientUnderLock(&g_resServ, hOwnerClient, &pRsClient);
    if (status == NV_OK)
        status = memGetByHandle(pRsClient, hMemory, &pMemory);
    if (status == NV_OK)
    {
        pMemDesc = pMemory->pMemDesc;
        if (pMemDesc == NULL)
            status = NV_ERR_INVALID_STATE;
        else if (memdescGetAddressSpace(pMemDesc) != ADDR_FBMEM)
            status = NV_ERR_NOT_SUPPORTED;
        else
            *pOffset = memdescGetPhysAddr(pMemDesc, AT_GPU, 0);
    }

    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * What this GPU reports about comptags, so the Rust side can decide whether a
 * compressed PTE kind may be honoured instead of guessing.
 *
 * Why a query and not a constant: the comptag line on Turing is not allocated
 * from a pool, it is a slice of the surface's physical address
 * (memmgrDetermineComptag_TU102 = 1 + physAddr[35:16]), but that is only true
 * in the two ONE-TO-ONE modes. There is a third mode, one-to-FOUR
 * (bUseOneToFourComptagLineAllocation), where it is not, and the RM's own
 * asserts in kgmmuFieldSetKindCompTags and kmemsysAllocComprResources accept
 * only one-to-one or raw. So "Turing, therefore physically-derived" is an
 * inference this file must not make on the Rust layer's behalf -- it reports
 * what the GPU says and lets the caller refuse what it does not understand.
 *
 * Read-only: no allocation, no mapping, no state change. Safe to call at any
 * time after GR alloc, and it reports the whole picture rather than a verdict
 * so that /proc can print why compression is off on a given board.
 */
typedef struct EclipseRmComptagCaps
{
    NvU32 oneToOne;          /* bOneToOneComptagLineAllocation */
    NvU32 oneToFour;         /* bUseOneToFourComptagLineAllocation */
    NvU32 rawMode;           /* bUseRawModeComptaglineAllocation */
    NvU32 compbitBackingOff; /* bDisableCompbitBacking */
    NvU32 postL2Off;         /* bDisablePostL2Compression */
    NvU32 scrubOnFree;       /* memmgrIsScrubOnFreeEnabled */
    NvU32 vasForCe;          /* memmgrUseVasForCeMemoryOps */
    NvU32 comprPageShift;    /* log2(comprPageSize); 16 on Turing */
} EclipseRmComptagCaps;

NV_STATUS eclipse_rm_comptag_caps(NvU32 gpuInstance, EclipseRmComptagCaps *pOut)
{
    OBJGPU *pGpu;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    MemoryManager *pMemoryManager = NULL;
    const MEMORY_SYSTEM_STATIC_CONFIG *pCfg = NULL;

    if (pOut == NULL)
        return NV_ERR_INVALID_ARGUMENT;
    portMemSet(pOut, 0, sizeof(*pOut));

    if (!g_grAllocDone[gpuInstance])
        return NV_ERR_INVALID_STATE;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return NV_ERR_INVALID_ARGUMENT;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);
    pCfg = kmemsysGetStaticConfig(pGpu, GPU_GET_KERNEL_MEMORY_SYSTEM(pGpu));
    if (pMemoryManager == NULL || pCfg == NULL)
    {
        status = NV_ERR_INVALID_STATE;
    }
    else
    {
        pOut->oneToOne          = pCfg->bOneToOneComptagLineAllocation ? 1 : 0;
        pOut->oneToFour         = pCfg->bUseOneToFourComptagLineAllocation ? 1 : 0;
        pOut->rawMode           = pCfg->bUseRawModeComptaglineAllocation ? 1 : 0;
        pOut->compbitBackingOff = pCfg->bDisableCompbitBacking ? 1 : 0;
        pOut->postL2Off         = pCfg->bDisablePostL2Compression ? 1 : 0;
        pOut->scrubOnFree       = memmgrIsScrubOnFreeEnabled(pMemoryManager) ? 1 : 0;
        pOut->vasForCe          = memmgrUseVasForCeMemoryOps(pMemoryManager) ? 1 : 0;
        pOut->comprPageShift    = pCfg->comprPageShift;
        nv_printf(0, "[eclipse-rm-trace] comptag caps: 1:1=%u 1:4=%u raw=%u "
                     "compbit_off=%u postL2_off=%u scrub=%u vas_ce=%u shift=%u\n",
                  pOut->oneToOne, pOut->oneToFour, pOut->rawMode,
                  pOut->compbitBackingOff, pOut->postL2Off,
                  pOut->scrubOnFree, pOut->vasForCe, pOut->comprPageShift);
    }

    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * NVC57E window-channel ISO surface flip -- real display-engine scanout of a
 * GEM VRAM framebuffer. Reuses the NVC570/NVC57D ladder from hwcursor when
 * already up; otherwise brings that ladder up first (cursor plane stays idle
 * until nvidia.hwcursor programs it).
 *
 * Opt-in only (nvidia.surfaceflip). Does NOT reprogram raster/SOR -- the head
 * stays lit by UEFI GOP; we only point a window at the client's VRAM BO.
 * Failure leaves software/CE scanout in charge.
 */

typedef struct EclipseHwFlipInit
{
    NvU32 coreEnsureStatus; /* hwcursor_init / reuse */
    NvU32 winPbMemStatus;
    NvU32 winPbDmaStatus;
    NvU32 winChanStatus;
    NvU32 winMapStatus;
    NvU32 ownerStatus;      /* WINDOW_SET_CONTROL via core */
    NvU32 windowIdx;
} EclipseHwFlipInit;

#define ECLIPSE_HWFLIP_PB_SIZE 4096

/* Slots in the ISO ctxdma table. Four covers any swapchain a compositor
 * actually rotates (wlroots keeps two or three buffers), so in steady state a
 * flip allocates nothing and frees nothing. */
#define ECLIPSE_HWFLIP_ISO_SLOTS 4

typedef struct EclipseHwFlipState
{
    NvU32  hWinPbMem;
    NvU32  hWinPbDma;
    NvU32  hWin;
    /* One ISO ctxdma per client framebuffer, kept across flips; see
     * hwflip_iso_ctxdma for why this is a table and not a single entry. */
    struct
    {
        NvU32 hMem;                  /* client memory handle; 0 = empty slot */
        NvU32 hDma;                  /* the ISO ctxdma built over it */
        MEMORY_DESCRIPTOR *pMemDesc; /* what hMem named when hDma was built */
        NvU64 useSeq;                /* isoSeq at this slot's last use */
    } iso[ECLIPSE_HWFLIP_ISO_SLOTS];
    NvU64  isoSeq;
    NvU64  isoBuilds;        /* ctxdmas allocated since boot (cache misses) */
    volatile EclipseDispDmaControl *pWinCtl;
    NvU8  *pWinPbCpu;
    NvU32  winPbPut;
    NvU32  windowIdx;
    NvU32  head;
    NvBool ownerProgrammed;
    NvBool ready;
} EclipseHwFlipState;

/* Per GPU, for the same reason as g_hwcurAll. */
static EclipseHwFlipState g_hwflipAll[ECLIPSE_MAX_GPUS];

static EclipseHwFlipState *hwflip_of(NvU32 gpuInstance)
{
    return (gpuInstance < ECLIPSE_MAX_GPUS) ? &g_hwflipAll[gpuInstance] : NULL;
}

static void hwflip_win_method(EclipseHwFlipState *hf, NvU32 method, const NvU32 *args, NvU32 count)
{
    volatile NvU32 *pb;
    NvU32 i;
    if ((hf->winPbPut + 4 * (count + 2)) > (ECLIPSE_HWFLIP_PB_SIZE - 8))
    {
        pb = (volatile NvU32 *)(hf->pWinPbCpu + hf->winPbPut);
        pb[0] = DRF_DEF(C57E, _DMA, _OPCODE, _JUMP) |
                DRF_NUM(C57E, _DMA, _METHOD_OFFSET, 0);
        hf->winPbPut = 0;
    }
    pb = (volatile NvU32 *)(hf->pWinPbCpu + hf->winPbPut);
    pb[0] = DRF_DEF(C57E, _DMA, _OPCODE, _METHOD) |
            DRF_NUM(C57E, _DMA, _METHOD_COUNT, count) |
            DRF_NUM(C57E, _DMA, _METHOD_OFFSET, method >> 2);
    for (i = 0; i < count; i++)
        pb[1 + i] = args[i];
    hf->winPbPut += 4 * (count + 1);
}

/* Ring the window channel (Put = new byte offset) and return. Nothing here
 * waits for the display FE: a flip is a pushbuffer submission, and as in
 * nouveau the ioctl is over once the methods are kicked, not once the FE has
 * fetched them. The wait that used to sit here (Get == Put, polled 1 ms at a
 * time for up to 200 ms, under RmGate + the RM API and GPU locks) parked the
 * compositor inside PAGE_FLIP for as long as the FE took to consume the
 * UPDATE, and every other RM entry spun on the gate behind it. The pushbuffer
 * is protected instead at the START of the next flip: see
 * eclipse_rm_hwflip_pending() / the BUSY refusal in eclipse_rm_hwflip_surface(). */
static void hwflip_win_kick_nowait(EclipseHwFlipState *hf)
{
    osFlushCpuWriteCombineBuffer();
    hf->pWinCtl->Put = hf->winPbPut;
    osFlushCpuWriteCombineBuffer();
}

/* Same for the core channel, for the per-flip interlock UPDATE. The cursor
 * paths keep hwcur_core_kick(): a cursor image change is rare and may wait. */
static void hwcur_core_kick_nowait(EclipseHwCurState *hc)
{
    osFlushCpuWriteCombineBuffer();
    hc->pCoreCtl->Put = hc->pbPut;
    osFlushCpuWriteCombineBuffer();
}

/* True while the display FE has not fetched everything the last flip pushed
 * (window or core Get behind Put). Reads two mapped control words and no RM
 * state: callable without RmGate, from a poll loop. Not ready = nothing
 * pending. */
NvBool eclipse_rm_hwflip_pending(NvU32 gpuInstance)
{
    EclipseHwFlipState *hf = hwflip_of(gpuInstance);
    EclipseHwCurState *hc = hwcur_of(gpuInstance);
    if (hf == NULL || hc == NULL)
        return NV_FALSE;
    if (!hf->ready || hf->pWinCtl == NULL)
        return NV_FALSE;
    if (hf->pWinCtl->Get != hf->winPbPut)
        return NV_TRUE;
    if (hc->pCoreCtl != NULL && hc->pCoreCtl->Get != hc->pbPut)
        return NV_TRUE;
    return NV_FALSE;
}

/* Resolve -- building it only on a miss -- the ISO ctxdma covering `hMemory`.
 * Called with the RM API lock and the GPU locks held.
 *
 * This used to be a one-entry cache keyed on the handle alone, and a Wayland
 * compositor rotates a swapchain, so `hMemory` differed from the previous
 * flip on essentially EVERY frame: the cache missed every time, and the miss
 * path freed the old ctxdma and allocated a new one -- an RM object free plus
 * an RM object alloc per frame, inside the RM API lock and the GPU locks, on
 * the compositor's critical path. That is the cost the hardware flip exists
 * to remove.
 *
 * And the ctxdma it freed was the one describing the surface the display front
 * end was still displaying. The drain before a flip only proves the FE fetched
 * the previous flip's METHODS; with _BEGIN_MODE _NON_TEARING the surface those
 * methods named stays latched until the next vblank, which may not have
 * happened yet. So eviction here never takes the slot the previous flip used.
 *
 * Keyed on the memory descriptor as well as the handle: a client that frees a
 * buffer can have its handle number recycled for a different one, and then the
 * handle alone would match a ctxdma covering memory that is no longer there.
 */
static NV_STATUS hwflip_iso_ctxdma(EclipseHwFlipState *hf, RM_API *pRmApi, RsClient *pRsClient,
                                   NvU32 gpuInstance, NvU32 hMemory, NvU32 *phDma)
{
    NV_CONTEXT_DMA_ALLOCATION_PARAMS dp;
    Memory *pMemory = NULL;
    MEMORY_DESCRIPTOR *pMemDesc;
    NvU64 memSize;
    NvU64 newest = 0;
    NV_STATUS status;
    NvU32 hDma = 0;
    NvU32 i, victim;

    status = memGetByHandle(pRsClient, hMemory, &pMemory);
    if (status != NV_OK)
        return status;
    pMemDesc = pMemory->pMemDesc;
    if (pMemDesc == NULL)
        return NV_ERR_INVALID_STATE;

    for (i = 0; i < ECLIPSE_HWFLIP_ISO_SLOTS; i++)
    {
        if (hf->iso[i].useSeq > newest)
            newest = hf->iso[i].useSeq;
    }

    for (i = 0; i < ECLIPSE_HWFLIP_ISO_SLOTS; i++)
    {
        if (hf->iso[i].hDma != 0 &&
            hf->iso[i].hMem == hMemory &&
            hf->iso[i].pMemDesc == pMemDesc)
        {
            hf->iso[i].useSeq = ++hf->isoSeq;
            *phDma = hf->iso[i].hDma;
            return NV_OK;
        }
    }

    victim = ECLIPSE_HWFLIP_ISO_SLOTS;
    for (i = 0; i < ECLIPSE_HWFLIP_ISO_SLOTS; i++)
    {
        if (hf->iso[i].hDma == 0)
        {
            victim = i;
            break;
        }
    }
    if (victim == ECLIPSE_HWFLIP_ISO_SLOTS)
    {
        for (i = 0; i < ECLIPSE_HWFLIP_ISO_SLOTS; i++)
        {
            /* The previous flip's surface: the front end may still be
             * scanning it out, so its ctxdma is not ours to free. */
            if (hf->iso[i].useSeq == newest)
                continue;
            if (victim == ECLIPSE_HWFLIP_ISO_SLOTS ||
                hf->iso[i].useSeq < hf->iso[victim].useSeq)
                victim = i;
        }
        /* Unreachable while the table has more than one slot: at most one slot
         * can hold `newest`, so at least one is always evictable. */
        if (victim == ECLIPSE_HWFLIP_ISO_SLOTS)
            return NV_ERR_INVALID_STATE;
        pRmApi->Free(pRmApi, g_grAllocCache[gpuInstance].hClient, hf->iso[victim].hDma);
        hf->iso[victim].hDma = 0;
        hf->iso[victim].hMem = 0;
        hf->iso[victim].pMemDesc = NULL;
        hf->iso[victim].useSeq = 0;
    }

    memSize = memdescGetSize(pMemDesc);
    if (memSize == 0)
        return NV_ERR_INVALID_STATE;
    portMemSet(&dp, 0, sizeof(dp));
    dp.hMemory = hMemory;
    dp.offset = 0;
    dp.limit = memSize - 1;
    status = clientGenResourceHandle(pRsClient, &hDma);
    if (status != NV_OK)
        return status;
    status = pRmApi->AllocWithHandle(pRmApi, g_grAllocCache[gpuInstance].hClient,
                                     g_grAllocCache[gpuInstance].hDevice, hDma,
                                     NV01_CONTEXT_DMA, &dp, sizeof(dp));
    if (status != NV_OK)
        return status;

    hf->iso[victim].hDma = hDma;
    hf->iso[victim].hMem = hMemory;
    hf->iso[victim].pMemDesc = pMemDesc;
    hf->iso[victim].useSeq = ++hf->isoSeq;
    hf->isoBuilds++;
    *phDma = hDma;
    return NV_OK;
}

NV_STATUS eclipse_rm_hwflip_init(NvU32 gpuInstance, NvU32 head, EclipseHwFlipInit *pOut)
{
    EclipseHwFlipState *hf = hwflip_of(gpuInstance);
    EclipseHwCurState *hc = hwcur_of(gpuInstance);
    OBJGPU *pGpu;
    RM_API *pRmApi;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    MemoryManager *pMemoryManager;
    Memory *pPbMemory = NULL;
    EclipseHwCursorInit cursOut;

    if (pOut == NULL || hf == NULL || hc == NULL)
        return NV_ERR_INVALID_ARGUMENT;
    portMemSet(pOut, 0, sizeof(*pOut));
    pOut->coreEnsureStatus = pOut->winPbMemStatus = pOut->winPbDmaStatus = 0xFFFFFFFF;
    pOut->winChanStatus = pOut->winMapStatus = pOut->ownerStatus = 0xFFFFFFFF;
    pOut->windowIdx = head; /* one primary window per head for MVP */

    if (hf->ready)
    {
        pOut->coreEnsureStatus = NV_OK;
        pOut->winPbMemStatus = pOut->winPbDmaStatus = pOut->winChanStatus = NV_OK;
        pOut->winMapStatus = pOut->ownerStatus = NV_OK;
        pOut->windowIdx = hf->windowIdx;
        return NV_OK;
    }
    if (!g_grAllocDone[gpuInstance])
        return NV_ERR_INVALID_STATE;

    /* Need NVC570 + NVC57D. Reuse hwcursor ladder (idempotent) — cursor plane
     * stays disabled until an explicit hwcursor_image. */
    if (!hc->ready)
    {
        pOut->coreEnsureStatus = eclipse_rm_hwcursor_init(gpuInstance, head, &cursOut);
        if (pOut->coreEnsureStatus != NV_OK || !hc->ready)
        {
            nv_printf(0, "[eclipse-rm-trace] hwflip: core ensure failed -> 0x%x\n",
                      pOut->coreEnsureStatus);
            return NV_ERR_GENERIC;
        }
    }
    else
        pOut->coreEnsureStatus = NV_OK;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL || !pGpu->gspRmInitialized)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return (pGpu == NULL) ? NV_ERR_INVALID_ARGUMENT : NV_ERR_INVALID_STATE;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pRmApi = rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL);
    pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);
    status = serverGetClientUnderLock(&g_resServ, g_grAllocCache[gpuInstance].hClient, &pRsClient);
    if (status != NV_OK)
        goto unlock;

    hf->head = head;
    hf->windowIdx = head;

    /* Window pushbuffer (separate from core PB). */
    {
        NV_MEMORY_ALLOCATION_PARAMS mp;
        NV_CONTEXT_DMA_ALLOCATION_PARAMS dp;
        portMemSet(&mp, 0, sizeof(mp));
        mp.owner = HEAP_OWNER_RM_CLIENT_GENERIC;
        mp.type = NVOS32_TYPE_IMAGE;
        mp.size = ECLIPSE_HWFLIP_PB_SIZE;
        mp.attr = DRF_DEF(OS32, _ATTR, _LOCATION, _PCI) |
                  DRF_DEF(OS32, _ATTR, _PHYSICALITY, _CONTIGUOUS) |
                  DRF_DEF(OS32, _ATTR, _COHERENCY, _CACHED);
        mp.attr2 = NVOS32_ATTR2_NONE;
        status = clientGenResourceHandle(pRsClient, &hf->hWinPbMem);
        if (status != NV_OK) goto unlock;
        pOut->winPbMemStatus = pRmApi->AllocWithHandle(pRmApi, g_grAllocCache[gpuInstance].hClient,
                                                       g_grAllocCache[gpuInstance].hDevice, hf->hWinPbMem,
                                                       NV01_MEMORY_SYSTEM, &mp, sizeof(mp));
        nv_printf(0, "[eclipse-rm-trace] hwflip: win pb -> 0x%x hMem=0x%x\n",
                  pOut->winPbMemStatus, hf->hWinPbMem);
        if (pOut->winPbMemStatus != NV_OK) goto unlock;

        portMemSet(&dp, 0, sizeof(dp));
        dp.hMemory = hf->hWinPbMem;
        dp.offset = 0;
        dp.limit = ECLIPSE_HWFLIP_PB_SIZE - 1;
        status = clientGenResourceHandle(pRsClient, &hf->hWinPbDma);
        if (status != NV_OK) goto unlock;
        pOut->winPbDmaStatus = pRmApi->AllocWithHandle(pRmApi, g_grAllocCache[gpuInstance].hClient,
                                                       g_grAllocCache[gpuInstance].hDevice, hf->hWinPbDma,
                                                       NV01_CONTEXT_DMA, &dp, sizeof(dp));
        if (pOut->winPbDmaStatus != NV_OK) goto unlock;
    }

    /* NVC57E window channel. channelInstance = window index. */
    {
        NV50VAIO_CHANNELDMA_ALLOCATION_PARAMETERS cp;
        portMemSet(&cp, 0, sizeof(cp));
        cp.channelInstance = hf->windowIdx;
        cp.hObjectBuffer = hf->hWinPbDma;
        cp.hObjectNotify = hc->hNotDma;
        cp.offset = 0;
        cp.channelPBSize = PB_SIZE_4KB;
        cp.subDeviceId = 1;
        status = clientGenResourceHandle(pRsClient, &hf->hWin);
        if (status != NV_OK) goto unlock;
        pOut->winChanStatus = pRmApi->AllocWithHandle(pRmApi, g_grAllocCache[gpuInstance].hClient,
                                                      hc->hDisp, hf->hWin,
                                                      NVC57E_WINDOW_CHANNEL_DMA, &cp, sizeof(cp));
        hf->pWinCtl = (volatile EclipseDispDmaControl *)(NvUPtr)cp.pControl;
        nv_printf(0, "[eclipse-rm-trace] hwflip: NVC57E win%u -> 0x%x hWin=0x%x pCtl=0x%llx\n",
                  hf->windowIdx, pOut->winChanStatus, hf->hWin,
                  (NvU64)(NvUPtr)cp.pControl);
        if (pOut->winChanStatus != NV_OK || hf->pWinCtl == NULL) goto unlock;
    }

    status = memGetByHandle(pRsClient, hf->hWinPbMem, &pPbMemory);
    if (status == NV_OK && pPbMemory->pMemDesc != NULL)
    {
        hf->pWinPbCpu = memmgrMemDescBeginTransfer(pMemoryManager,
                                                        pPbMemory->pMemDesc,
                                                        TRANSFER_FLAGS_NONE);
    }
    pOut->winMapStatus = (hf->pWinPbCpu != NULL) ? NV_OK : NV_ERR_GENERIC;
    if (pOut->winMapStatus != NV_OK) goto unlock;

    /* Own the window on this head + allow RGB packed 4 BPP (XRGB8888). */
    {
        NvU32 args[1];
        args[0] = DRF_NUM(C57D, _WINDOW_SET_CONTROL, _OWNER,
                          NVC57D_WINDOW_SET_CONTROL_OWNER_HEAD(head));
        hwcur_core_method(hc, NVC57D_WINDOW_SET_CONTROL(hf->windowIdx), args, 1);
        args[0] = DRF_DEF(C57D, _WINDOW_SET_WINDOW_FORMAT_USAGE_BOUNDS,
                          _RGB_PACKED4BPP, _TRUE);
        hwcur_core_method(hc, NVC57D_WINDOW_SET_WINDOW_FORMAT_USAGE_BOUNDS(hf->windowIdx),
                          args, 1);
        args[0] = DRF_NUM(C57D, _WINDOW_SET_WINDOW_USAGE_BOUNDS,
                          _MAX_PIXELS_FETCHED_PER_LINE, 0x7FFF) |
                  DRF_DEF(C57D, _WINDOW_SET_WINDOW_USAGE_BOUNDS,
                          _INPUT_SCALER_TAPS, _TAPS_2);
        hwcur_core_method(hc, NVC57D_WINDOW_SET_WINDOW_USAGE_BOUNDS(hf->windowIdx),
                          args, 1);
        args[0] = 0;
        hwcur_core_method(hc, NVC57D_UPDATE, args, 1);
        pOut->ownerStatus = hwcur_core_kick(hc, 200);
        if (pOut->ownerStatus != NV_OK) goto unlock;
        hf->ownerProgrammed = NV_TRUE;
    }

    hf->winPbPut = 0;
    hf->ready = NV_TRUE;
    nv_printf(0, "[eclipse-rm-trace] hwflip: READY (head %u window %u)\n",
              head, hf->windowIdx);

unlock:
    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return hf->ready ? NV_OK : NV_ERR_GENERIC;
}

/*
 * Point the window ISO surface at GEM VRAM `hMemory` + `fbmemOffset` and flip.
 * Pitch is bytes/line; programmed to the HW as 64-byte units.
 */
NV_STATUS eclipse_rm_hwflip_surface(
    NvU32 gpuInstance,
    NvU32 hMemory,
    NvU64 fbmemOffset,
    NvU32 width,
    NvU32 height,
    NvU32 pitchBytes)
{
    EclipseHwFlipState *hf = hwflip_of(gpuInstance);
    EclipseHwCurState *hc = hwcur_of(gpuInstance);
    OBJGPU *pGpu;
    RM_API *pRmApi;
    NV_STATUS status;
    THREAD_STATE_NODE threadState;
    RsClient *pRsClient = NULL;
    NvU32 args[2];
    NvU32 pitchUnits;
    NvU32 hIsoDma = 0;

    if (hf == NULL || hc == NULL || !hf->ready || hMemory == 0 || width == 0 || height == 0 || pitchBytes == 0)
        return NV_ERR_INVALID_STATE;
    /* The previous flip's methods are still being fetched: writing more would
     * append behind an UPDATE the FE has not executed (and, 4 KiB later, wrap
     * onto methods it has not read). The caller drains with
     * eclipse_rm_hwflip_pending() first, outside every lock, so this is the
     * safety net, not the wait. Nothing has been written when it fires. */
    if (eclipse_rm_hwflip_pending(gpuInstance))
        return NV_ERR_BUSY_RETRY;
    if ((pitchBytes & 63) != 0)
        return NV_ERR_INVALID_ARGUMENT; /* must be 64 B aligned for ISO pitch units */
    /* Nouveau wndwc57e: SET_OFFSET is in 256-byte units; plane offset must be
     * 256 B aligned. `fbmemOffset` is the offset WITHIN the GEM/ctxdma — NOT
     * the absolute AT_GPU address (that bug painted the desktop as diagonal
     * snow). */
    if ((fbmemOffset & 0xFFULL) != 0)
        return NV_ERR_INVALID_ARGUMENT;
    pitchUnits = pitchBytes >> 6;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pGpu = gpumgrGetGpu(gpuInstance);
    if (pGpu == NULL)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return NV_ERR_INVALID_ARGUMENT;
    }
    status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_INIT);
    if (status != NV_OK)
    {
        rmapiLockRelease();
        gpumgrThreadDisableExpandedGpuVisibility();
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }
    pRmApi = rmapiGetInterface(RMAPI_GPU_LOCK_INTERNAL);
    status = serverGetClientUnderLock(&g_resServ, g_grAllocCache[gpuInstance].hClient, &pRsClient);
    if (status != NV_OK)
        goto unlock;

    /* The ISO ctxdma covering this framebuffer, built once per buffer and
     * then reused as the compositor rotates its swapchain. */
    status = hwflip_iso_ctxdma(hf, pRmApi, pRsClient, gpuInstance,
                               hMemory, &hIsoDma);
    if (status != NV_OK)
        goto unlock;

    /* Window surface program (pitch-linear XRGB8888) — match nouveau wndwc57e. */
    args[0] = DRF_NUM(C57E, _SET_SIZE, _WIDTH, width) |
              DRF_NUM(C57E, _SET_SIZE, _HEIGHT, height);
    hwflip_win_method(hf, NVC57E_SET_SIZE, args, 1);

    args[0] = DRF_DEF(C57E, _SET_STORAGE, _MEMORY_LAYOUT, _PITCH);
    hwflip_win_method(hf, NVC57E_SET_STORAGE, args, 1);

    args[0] = DRF_DEF(C57E, _SET_PARAMS, _FORMAT, _X8R8G8B8);
    hwflip_win_method(hf, NVC57E_SET_PARAMS, args, 1);

    args[0] = DRF_NUM(C57E, _SET_PLANAR_STORAGE, _PITCH, pitchUnits);
    hwflip_win_method(hf, NVC57E_SET_PLANAR_STORAGE(0), args, 1);

    args[0] = hIsoDma;
    hwflip_win_method(hf, NVC57E_SET_CONTEXT_DMA_ISO(0), args, 1);

    /* Origin in 256-byte units, relative to the ISO ctxdma (BO start = 0). */
    args[0] = (NvU32)(fbmemOffset >> 8);
    hwflip_win_method(hf, NVC57E_SET_OFFSET(0), args, 1);

    args[0] = 0; /* point-in (0,0) */
    hwflip_win_method(hf, NVC57E_SET_POINT_IN(0), args, 1);

    args[0] = DRF_NUM(C57E, _SET_SIZE_IN, _WIDTH, width) |
              DRF_NUM(C57E, _SET_SIZE_IN, _HEIGHT, height);
    hwflip_win_method(hf, NVC57E_SET_SIZE_IN, args, 1);

    args[0] = DRF_NUM(C57E, _SET_SIZE_OUT, _WIDTH, width) |
              DRF_NUM(C57E, _SET_SIZE_OUT, _HEIGHT, height);
    hwflip_win_method(hf, NVC57E_SET_SIZE_OUT, args, 1);

    args[0] = DRF_DEF(C57E, _SET_PRESENT_CONTROL, _BEGIN_MODE, _NON_TEARING);
    hwflip_win_method(hf, NVC57E_SET_PRESENT_CONTROL, args, 1);

    args[0] = 0;
    hwflip_win_method(hf, NVC57E_UPDATE, args, 1);
    hwflip_win_kick_nowait(hf);

    /* Core interlock with this window + RELEASE_ELV so the FE latches. Kicked
     * without waiting as well: the flip completes at the panel's next vblank
     * on its own, and the next flip checks eclipse_rm_hwflip_pending() before
     * it writes. */
    args[0] = (NvU32)(1u << (hf->windowIdx & 31));
    hwcur_core_method(hc, NVC57D_SET_WINDOW_INTERLOCK_FLAGS, args, 1);
    args[0] = DRF_DEF(C57D, _UPDATE, _RELEASE_ELV, _TRUE);
    hwcur_core_method(hc, NVC57D_UPDATE, args, 1);
    hwcur_core_kick_nowait(hc);
    status = NV_OK;

unlock:
    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
    rmapiLockRelease();
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

NvBool eclipse_rm_hwflip_ready(NvU32 gpuInstance)
{
    EclipseHwFlipState *hf = hwflip_of(gpuInstance);
    return hf != NULL && hf->ready;
}

/* ISO ctxdmas allocated since boot. One per distinct framebuffer the
 * compositor ever flips is the healthy number; one per flip means the table
 * above is thrashing and every frame is paying an RM alloc. */
NvU64 eclipse_rm_hwflip_iso_builds(NvU32 gpuInstance)
{
    EclipseHwFlipState *hf = hwflip_of(gpuInstance);
    return (hf != NULL) ? hf->isoBuilds : 0;
}
