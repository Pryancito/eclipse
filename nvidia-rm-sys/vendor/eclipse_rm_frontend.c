/*
 * eclipse_rm_frontend.c -- the RM half of /dev/nvidiactl.
 *
 * OUR code, not NVIDIA's. NVIDIA's user-mode driver (libcuda, libnvidia-ml,
 * and through them nvidia-smi and every CUDA program) does not speak DRM: it
 * opens /dev/nvidiactl and /dev/nvidia<N> and drives the Resource Manager
 * through the `NV_ESC_RM_*` escapes. On Linux those land in
 * `arch/nvalloc/unix/src/escape.c` (`RmIoctl`), reached from
 * `kernel-open/nvidia/nv.c` (`nvidia_ioctl`) by way of `rm_ioctl` in
 * `osapi.c`. build.rs leaves all of `arch/nvalloc/unix/src/` out of Eclipse
 * on purpose (it is the Linux platform layer, replaced by os_interface.rs),
 * so the escapes had nowhere to land.
 *
 * This file is the subset of `RmIoctl` that the RM core needs to serve a
 * user-mode client, transliterated case by case: RM_ALLOC (both the NVOS21
 * and the NVOS64 "access" shape), RM_FREE, RM_CONTROL, RM_DUP_OBJECT and
 * RM_SHARE. Every case validates the payload size exactly as escape.c does
 * and calls the same `Nv0x...WithSecInfo` entry point with the same security
 * info, so a call that works against nvidia.ko works here and a call
 * nvidia.ko refuses is refused here, by the same RM code.
 *
 * RM_MAP_MEMORY and RM_UNMAP_MEMORY are here too, with the part of
 * osapi.c's rm_create_mmap_context that validates a mapping before the
 * kernel side attaches it to the file the client will mmap (see
 * "User mappings" below).
 *
 * And os.c's walk over an object's event notifications (osNotifyEvent and
 * the osEventNotification family), which hands each OS event that fires to
 * the registration the client made for it (see "OS events" below).
 *
 * And what /dev/nvidia-uvm asks of the RM for a GPU VA space it does not own
 * the page tables of (see "UVM" below).
 *
 * And RM_ALLOC_MEMORY of an OS descriptor, a client's own memory made RM
 * memory, with escape.c's RmAllocOsDescriptor and RmCreateOsDescriptor
 * (see "OS descriptors" below), and RM_UPDATE_DEVICE_MAPPING_INFO, with
 * osapi.c's rm_update_device_mapping_info.
 *
 * What is NOT here yet, and answers NV_ERR_NOT_SUPPORTED (which the kernel
 * side turns into EINVAL, like an unknown escape on Linux): RM_ALLOC_MEMORY
 * of any other class, and the two controls that carry a device fd inside
 * their parameters (NV00FD_CTRL_CMD_ATTACH_GPU, NV00E0_CTRL_CMD_EXPORT_MEM).
 * The nv.c-level escapes (CARD_INFO, CHECK_VERSION_STR, ATTACH_GPUS_TO_FD,
 * REGISTER_FD, ...) are not RM calls on Linux either and live on the Rust
 * side (linux-object/src/fs/devfs/nvidia.rs), and so do the three OS-event
 * escapes, which rm_ioctl serves before RmIoctl without entering the RM
 * core (ALLOC_OS_EVENT, FREE_OS_EVENT, RM_GET_EVENT_DATA).
 *
 * RM_VID_HEAP_CONTROL is here: cuMemAlloc's VRAM path (ALLOC_SIZE / …)
 * goes through Nv04VidHeapControlWithSecInfo; ALLOC_OS_DESCRIPTOR reuses
 * the same RmCreateOsDescriptor transliteration as RM_ALLOC_MEMORY.
 *
 * Two departures from Linux, both forced by how Eclipse brings the RM up:
 *
 * - Every entry enables "expanded GPU visibility" for the call, like every
 *   other entry point in eclipse_rm_init.c. Eclipse attaches and state-loads
 *   GPUs from its own ladder, not from RmInitAdapter, and gpumgrGetGpu
 *   refuses a GPU whose STATE_INITIALIZED property that ladder never set.
 * - The parameters are in user memory (PARAM_LOCATION_USER, as on Linux), so
 *   the RM copies them with os_memcpy_from_user / os_memcpy_to_user. Those
 *   answer only while a front-end call is in flight (frontend.rs).
 */
#include "core/prelude.h"
#include "core/locks.h"
#include "core/thread_state.h"
#include "gpu_mgr/gpu_mgr.h"
#include "gpu/gpu.h"
#include "rmapi/rmapi.h"
#include "rmapi/exports.h"
#include "resserv/rs_server.h"
#include "nvos.h"
#include "nv_escape.h"
#include "nv-ioctl.h"
#include "nv-ioctl-numa.h"
#include "nvUnixVersion.h"
#include "class/cl0000.h"      /* NV01_ROOT, NV01_ROOT_CLIENT */
#include "class/cl0001.h"      /* NV01_ROOT_NON_PRIV */
#include "class/cl0005.h"      /* NV01_EVENT */
#include "class/cl90cd.h"      /* NV_EVENT_BUFFER_BIND */
#include "ctrl/ctrl0000/ctrl0000gpu.h" /* NV0000_CTRL_GPU_INVALID_ID */
#include "ctrl/ctrl2080/ctrl2080gpu.h" /* NV2080_GPU_CMD_GPU_GET_GID_FLAGS */
#include "ctrl/ctrl00fd.h"     /* NV00FD_CTRL_CMD_ATTACH_GPU */
#include "ctrl/ctrl00e0.h"     /* NV00E0_CTRL_CMD_EXPORT_MEM */
#include "os/os.h"
#include "os/nv_memory_type.h"
#include "gpu/bus/kern_bus.h"
#include "gpu/device/device.h"
#include "gpu/subdevice/subdevice.h"
#include "gpu/mem_mgr/mem_desc.h"
#include "gpu/mem_mgr/rm_page_size.h"
#include "gpu/mem_mgr/vaspace_api.h"
#include "mem_mgr/gpu_vaspace.h"   /* OBJGVASPACE: the ranges a failed map reports */
#include "gpu/mem_mgr/ce_utils.h"  /* ceutilsMemcopy: a block of managed memory moved */
#include "gpu/fifo/kernel_channel.h" /* kchannelGetIter: the channels of a VA space */
#include "ctrl/ctrl2080/ctrl2080fifo.h" /* NV2080_CTRL_CMD_FIFO_DISABLE_CHANNELS */
#include "ctrl/ctrl0050.h"         /* NV0050_CTRL_MEMCOPY_FLAGS_ASYNC */
#include "class/cl0040.h"      /* NV01_MEMORY_LOCAL_USER */
#include "class/cl003e.h"      /* NV01_MEMORY_SYSTEM */
#include "class/cl0071.h"      /* NV01_MEMORY_SYSTEM_OS_DESCRIPTOR */
#include "os-interface.h"      /* os_memcpy_from_user / os_memcpy_to_user */
#include "class/cl50a0.h"      /* NV50_MEMORY_VIRTUAL */
#include "mem_mgr/mem.h"
#include "rmapi/rs_utils.h"
#include "rmapi/resource_fwd_decls.h" /* classId(KernelCcuApi), classId(KernelChannel) */
#include "rmapi/event.h"       /* EVENTNOTIFICATION */
#include "nv-unix-nvos-params-wrappers.h" /* nv_ioctl_nvos33_parameters_with_fd */
#include "eclipse_rm_mem.h"
#include "platform/p2p/p2p_caps.h" /* p2pGetCapsStatus */
#include "gpu/gsp/kernel_gsp.h"   /* kgspRpcRecvEvents: the GSP event queue, polled */
#include "gpu/falcon/kernel_falcon.h"
#include "published/turing/tu102/dev_falcon_v4.h" /* NV_PFALCON_FALCON_IRQSTAT/IRQSCLR */
#include "ctrl/ctrl0000/ctrl0000system.h" /* NV0000_P2P_CAPS_STATUS_* */
#include "gpu/intr/intr.h"     /* intrServiceNonStall_HAL */

extern RsServer g_resServ;

/* frontend/events.rs: the OS-event registrations (see "OS events" below). */
void eclipse_rm_frontend_post_event(NvP64 event, NvHandle hEvent, NvU32 notifyIndex,
                                    NvU32 info32, NvU16 info16, NvU32 bDataValid);
void rm_client_free_os_events(NvHandle client);

/*
 * User mappings.
 *
 * On Linux a client maps RM memory in two steps. RM_MAP_MEMORY asks the RM
 * for a CPU mapping, and the RM answers with an "address" that is really a
 * physical one (the bus address of a BAR window, or of a system-memory
 * page); escape.c then has rm_create_mmap_context validate it and record it
 * on the /dev/nvidia* file the client named in the parameters
 * (nv_add_mapping_context_to_file). The client mmaps that file at offset 0,
 * and nvidia_mmap maps exactly what was recorded. One file holds one
 * mapping, so libnvidia opens a fresh file for each.
 *
 * Here the RM half is this file: the aperture windows osMapPciMemoryAreaUser
 * leaves for the call (below), the validation of a system-memory mapping
 * (RmGetAllocPrivate), and what is to be recorded (EclipseRmMmapContext).
 * The recording and the mmap are the kernel side's
 * (linux-object/src/fs/devfs/nvidia.rs), which resolved the client's fd
 * before the call.
 */

/*
 * Whether a front-end call is in flight: set by eclipse_rm_frontend_escape
 * for its whole length. The Rust half holds the RM gate around every call
 * into this file, so there is at most one.
 */
static NvBool s_bInCall = NV_FALSE;

NvBool eclipse_rm_frontend_in_call(void)
{
    return s_bInCall;
}

/*
 * What the call in flight asked: its escape, and the class (RM_ALLOC), the
 * control (RM_CONTROL) or the function (RM_VID_HEAP_CONTROL) when it is one
 * of those, 0 otherwise. The RM's asserts carry it into dmesg, which says
 * which of a CUDA program's calls trips one.
 */
static NvU32 s_curCmd;
static NvU32 s_curWhat;

NvBool eclipse_rm_frontend_current(NvU32 *pCmd, NvU32 *pWhat)
{
    if (pCmd != NULL)
    {
        *pCmd = s_curCmd;
    }
    if (pWhat != NULL)
    {
        *pWhat = s_curWhat;
    }
    return s_bInCall;
}

static NvU32 _eclipse_rm_frontend_what(NvU32 cmd, const void *pData, NvU32 dataSize)
{
    switch (cmd)
    {
        case NV_ESC_RM_ALLOC:
            return (dataSize >= sizeof(NVOS21_PARAMETERS)) ?
                ((const NVOS21_PARAMETERS *)pData)->hClass : 0;
        case NV_ESC_RM_CONTROL:
            return (dataSize >= sizeof(NVOS54_PARAMETERS)) ?
                ((const NVOS54_PARAMETERS *)pData)->cmd : 0;
        case NV_ESC_RM_VID_HEAP_CONTROL:
            return (dataSize >= sizeof(NVOS32_PARAMETERS)) ?
                ((const NVOS32_PARAMETERS *)pData)->function : 0;
        default:
            return 0;
    }
}

/*
 * The aperture window the RM mapped for the client during the call in
 * flight, waiting for RM_MAP_MEMORY to record it: the
 * nv_usermap_access_params_t os.c's osMapPciMemoryAreaUser leaves in
 * TLS_ENTRY_ID_MAPPING_CONTEXT for RmCreateMmapContextLocked to pick up.
 *
 * Unlike that TLS entry it never outlives the call. One the call does not
 * use (the map failed after the window was mapped, or an escape that is not
 * RM_MAP_MEMORY mapped one for the client) is dropped when the call ends; on
 * Linux it stays, and the next RM_MAP_MEMORY on that thread records it in
 * place of its own mapping, unvalidated.
 */
typedef struct
{
    NvBool bValid;
    NvU64  numRanges;
    NvU64  start;      /* the first range's first byte, page aligned */
    NvU64  size;       /* every range, the last one rounded up to a page */
    NvU32  caching;    /* NV_MEMORY_* */
} EclipsePendingUserMap;

static EclipsePendingUserMap s_pending;

/*
 * osMapPciMemoryAreaUser (os.c): the "address" of a user mapping of a GPU
 * aperture is its bus address, and the window is left for RM_MAP_MEMORY to
 * record. Outside a front-end call nothing can use one, and this answers
 * NV_ERR_NOT_SUPPORTED, as it always did.
 */
NV_STATUS osMapPciMemoryAreaUser(
    OS_GPU_INFO *pOsGpuInfo,
    MemoryArea   memArea,
    NvU32        protect,
    NvU32        mode,
    NvP64       *pVirtualAddress,
    NvP64       *pPriv
)
{
    NvU64 start;
    NvU64 diffStart;
    NvU64 size;
    NvU64 i;

    (void) pOsGpuInfo;
    (void) protect;

    if (memArea.numRanges == 0)
    {
        *pVirtualAddress = (NvP64) NULL;
        *pPriv = NULL;
        return NV_OK;
    }

    if (!s_bInCall)
    {
        return NV_ERR_NOT_SUPPORTED;
    }

    /* Linux aligns the first range down and the last one up, in place. */
    start = NV_ALIGN_DOWN64(memArea.pRanges[0].start, RM_PAGE_SIZE);
    diffStart = memArea.pRanges[0].start - start;
    size = diffStart;
    for (i = 0; i < memArea.numRanges; i++)
    {
        if (!portSafeAddU64(size, memArea.pRanges[i].size, &size))
        {
            return NV_ERR_INVALID_LIMIT;
        }
    }
    if (!portSafeAddU64(size, RM_PAGE_SIZE - 1, &size))
    {
        return NV_ERR_INVALID_LIMIT;
    }
    size = NV_ALIGN_DOWN64(size, RM_PAGE_SIZE);

    s_pending.bValid = NV_TRUE;
    s_pending.numRanges = memArea.numRanges;
    s_pending.start = start;
    s_pending.size = size;
    s_pending.caching = mode;

    *pVirtualAddress = (NvP64) (start + diffStart);
    return NV_OK;
}

/* osMapPciMemoryUser (os.c): one range of osMapPciMemoryAreaUser. */
NV_STATUS osMapPciMemoryUser(
    OS_GPU_INFO *pOsGpuInfo,
    RmPhysAddr   busAddress,
    NvU64        length,
    NvU32        Protect,
    NvP64       *pVirtualAddress,
    NvP64       *pPriv,
    NvU32        modeFlag
)
{
    MemoryArea memArea;
    MemoryRange memRange;

    memArea.numRanges = 1;
    memArea.pRanges = &memRange;

    memRange.start = busAddress;
    memRange.size = length;

    return osMapPciMemoryAreaUser(pOsGpuInfo, memArea, Protect, modeFlag, pVirtualAddress, pPriv);
}

/* What EclipseRmMmapContext.memoryType says the mapping is of. */
#define ECLIPSE_MMAP_SYSTEM       0
#define ECLIPSE_MMAP_REGISTERS    1
#define ECLIPSE_MMAP_FRAMEBUFFER  2

/*
 * One validated user mapping, which the kernel side records on the file the
 * client named: nv_alloc_mapping_context_t, reduced to one physically
 * contiguous range. Shared with frontend.rs (`RawMmapContext`), and its size
 * is in LAYOUT.
 */
typedef struct
{
    NvU32 bValid;       /* there is a mapping to record                    */
    NvU32 bCtl;         /* system memory: the file must be /dev/nvidiactl   */
    NvU32 gpuInstance;  /* an aperture: the file must be this GPU's node    */
    NvU32 memoryType;   /* ECLIPSE_MMAP_*                                   */
    NvU32 caching;      /* NV_MEMORY_*: the aperture's, or the allocation's */
    NvU32 prot;         /* NV_PROTECT_*                                     */
    NvU64 start;        /* first byte, page aligned                         */
    NvU64 size;         /* bytes, whole pages: the exact length of an
                         * aperture mapping, the most of a system one       */
} EclipseRmMmapContext;

/* Whether [start, start + size) lies in [base, base + barSize). */
static NvBool _eclipse_rm_in_bar(NvU64 start, NvU64 size, NvU64 base, NvU64 barSize)
{
    NvU64 end;
    NvU64 barEnd;

    return (barSize != 0) && (size != 0) &&
           portSafeAddU64(start, size, &end) &&
           portSafeAddU64(base, barSize, &barEnd) &&
           (start >= base) && (end <= barEnd);
}

/*
 * RmGetAllocPrivate (osapi.c): the system-memory allocation behind
 * `hMemory` that the user address `offset` (a physical one,
 * osMapSystemMemory) points into, and the page it names.
 *
 * Linux also maps peer-I/O, carveout and external system memory here, whose
 * memData is an nv_alloc_t that some other Linux path made. Eclipse has none
 * of those paths, so only an allocation osAllocPagesInternal made, whose
 * memData is an EclipseSysmemAlloc, can be mapped.
 */
static NV_STATUS _eclipse_rm_get_alloc_private(
    RmClient            *pRmClient,
    NvHandle             hMemory,
    NvU64                offset,
    NvU64                length,
    NvU32               *pProtection,
    EclipseSysmemAlloc **ppAlloc,
    NvU64               *pPageIndex
)
{
    NV_STATUS rmStatus;
    PMEMORY_DESCRIPTOR pMemDesc;
    NvU64 pageOffset;
    NvU64 pageCount;
    NvU64 endingOffset;
    RsResourceRef *pResourceRef;
    RmResource *pRmResource;
    void *pMemData;

    *pProtection = NV_PROTECT_READ_WRITE;
    *ppAlloc = NULL;

    pageOffset = (offset & (RM_PAGE_SIZE - 1));
    offset -= pageOffset;

    NV_ASSERT_OR_RETURN(rmapiLockIsOwner(), NV_ERR_INVALID_LOCK_STATE);

    rmStatus = clientGetResourceRef(staticCast(pRmClient, RsClient),
        hMemory, &pResourceRef);
    if (rmStatus != NV_OK)
        return rmStatus;

    pRmResource = dynamicCast(pResourceRef->pResource, RmResource);
    if (pRmResource == NULL)
        return NV_ERR_INVALID_OBJECT;

    rmStatus = rmresGetMemoryMappingDescriptor(pRmResource, &pMemDesc);
    if (rmStatus != NV_OK)
        return rmStatus;

    if (!pMemDesc->Allocated ||
        (memdescGetAddressSpace(pMemDesc) != ADDR_SYSMEM))
    {
        NV_PRINTF(LEVEL_ERROR, "Mmap is not allowed\n");
        return NV_ERR_OBJECT_NOT_FOUND;
    }

    pMemData = memdescGetMemData(pMemDesc);
    if (pMemData == NULL)
        return NV_ERR_OBJECT_NOT_FOUND;

    rmStatus = os_match_mmap_offset(pMemData, offset, pPageIndex);
    if (rmStatus != NV_OK)
        return rmStatus;

    if (!portSafeAddU64(pageOffset, length, &endingOffset))
        return NV_ERR_INVALID_ARGUMENT;

    pageCount = (endingOffset / RM_PAGE_SIZE);

    if (!portSafeAddU64(*pPageIndex + ((endingOffset % RM_PAGE_SIZE) ? 1 : 0),
                        pageCount, &pageCount))
        return NV_ERR_INVALID_ARGUMENT;

    /* NV_RM_PAGES_TO_OS_PAGES is the identity with 4 KiB pages on both sides. */
    if (pageCount > pMemDesc->PageCount)
        return NV_ERR_INVALID_ARGUMENT;

    if (memdescGetFlag(pMemDesc, MEMDESC_FLAGS_USER_READ_ONLY))
        *pProtection = NV_PROTECT_READABLE;

    *ppAlloc = (EclipseSysmemAlloc *) pMemData;
    return NV_OK;
}

/*
 * RmCreateMmapContextLocked (osapi.c), up to nv_add_mapping_context_to_file,
 * which is the kernel side's: fills `pCtx` with what to record.
 *
 * Two departures. An aperture address with no window behind it is refused
 * rather than validated with NV2080_CTRL_CMD_GPU_VALIDATE_MEM_MAP_REQUEST:
 * every aperture mapping 580.178.04 makes for a client leaves a window
 * (osMapPciMemoryAreaUser), so only an address the client made up gets
 * there, and the RM's own check would need a per-GPU internal client this
 * port does not keep. And a window of more than one range (a discontiguous
 * BAR1 mapping) is refused for now: the kernel side maps one physical range.
 */
static NV_STATUS _eclipse_rm_create_mmap_context_locked(
    RmClient             *pRmClient,
    NvHandle              hDevice,
    NvHandle              hMemory,
    NvP64                 address,
    NvU64                 size,
    EclipseRmMmapContext *pCtx
)
{
    NV_STATUS status;
    OBJGPU *pGpu = NULL;
    RsClient *pClient = staticCast(pRmClient, RsClient);
    NvBool bClientMap = (pClient->hClient == hDevice);
    EclipseSysmemAlloc *pAlloc = NULL;
    NvU64 pageIndex = 0;
    NvU32 prot = 0;

    if (!bClientMap)
    {
        if (CliSetGpuContext(pClient->hClient, hDevice, &pGpu, NULL) != NV_OK)
        {
            Subdevice *pSubdevice;

            status = subdeviceGetByHandle(pClient, hDevice, &pSubdevice);
            if (status != NV_OK)
                return status;

            pGpu = GPU_RES_GET_GPU(pSubdevice);

            GPU_RES_SET_THREAD_BC_STATE(pSubdevice);
        }
    }

    if (s_pending.bValid)
    {
        KernelBus *pKernelBus;

        s_pending.bValid = NV_FALSE;

        /* Linux reads the GPU's nv_state_t here; with no GPU it has none. */
        if (pGpu == NULL)
            return NV_ERR_INVALID_ARGUMENT;

        if (s_pending.numRanges != 1)
        {
            NV_PRINTF(LEVEL_ERROR,
                      "a user mapping of %llu discontiguous ranges is not served yet\n",
                      s_pending.numRanges);
            return NV_ERR_NOT_SUPPORTED;
        }

        /* nvidia_mmap_helper's IS_REG_OFFSET / IS_FB_OFFSET, with the BAR
         * sizes the RM itself read from the GPU. */
        pKernelBus = GPU_GET_KERNEL_BUS(pGpu);
        if (_eclipse_rm_in_bar(s_pending.start, s_pending.size,
                               pGpu->busInfo.gpuPhysAddr,
                               kbusGetPciBarSize(pKernelBus, 0)))
        {
            pCtx->memoryType = ECLIPSE_MMAP_REGISTERS;
        }
        else if (_eclipse_rm_in_bar(s_pending.start, s_pending.size,
                                    gpumgrGetGpuPhysFbAddr(pGpu),
                                    kbusGetPciBarSize(pKernelBus, 1)))
        {
            pCtx->memoryType = ECLIPSE_MMAP_FRAMEBUFFER;
        }
        else
        {
            return NV_ERR_INVALID_ADDRESS;
        }

        pCtx->bCtl = NV_FALSE;
        pCtx->gpuInstance = pGpu->gpuInstance;
        pCtx->caching = s_pending.caching;
        pCtx->prot = NV_PROTECT_READ_WRITE;
        pCtx->start = s_pending.start;
        pCtx->size = s_pending.size;
        pCtx->bValid = NV_TRUE;
        return NV_OK;
    }

    /*
     * No window: a system-memory mapping, recorded on the control device,
     * once the address is found to name a page of `hMemory`'s allocation. An
     * aperture address fails here, since it names none.
     */
    status = _eclipse_rm_get_alloc_private(pRmClient, hMemory, (NvU64) address,
                                           size, &prot, &pAlloc, &pageIndex);
    if (status != NV_OK)
        return status;

    pCtx->bCtl = NV_TRUE;
    pCtx->gpuInstance = NV_U32_MAX;
    pCtx->memoryType = ECLIPSE_MMAP_SYSTEM;
    pCtx->caching = pAlloc->cacheType;
    pCtx->prot = prot;
    pCtx->start = pAlloc->physBase + (pageIndex * RM_PAGE_SIZE);
    pCtx->size = (pAlloc->pageCount - pageIndex) * RM_PAGE_SIZE;
    pCtx->bValid = NV_TRUE;
    return NV_OK;
}

/* rm_create_mmap_context (osapi.c): the locks around the above. */
static NV_STATUS _eclipse_rm_create_mmap_context(
    NvHandle              hClient,
    NvHandle              hDevice,
    NvHandle              hMemory,
    NvP64                 address,
    NvU64                 size,
    EclipseRmMmapContext *pCtx
)
{
    NV_STATUS rmStatus = NV_OK;
    // LOCK: acquire API lock
    if ((rmStatus = rmapiLockAcquire(RMAPI_LOCK_FLAGS_READ, RM_LOCK_MODULES_OSAPI)) == NV_OK)
    {
        CLIENT_ENTRY *pClientEntry;
        RmClient *pRmClient;

        if (NV_OK != serverutilAcquireClient(hClient, LOCK_ACCESS_READ, &pClientEntry,
                &pRmClient))
        {
            // UNLOCK: release API lock
            rmapiLockRelease();
            return NV_ERR_INVALID_CLIENT;
        }

        if (pRmClient->ProcID != osGetCurrentProcess())
        {
            rmStatus = NV_ERR_INVALID_CLIENT;
        }
        // LOCK: acquire GPUs lock
        else if ((rmStatus = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_OSAPI)) == NV_OK)
        {
            rmStatus = _eclipse_rm_create_mmap_context_locked(pRmClient, hDevice,
                                                              hMemory, address, size,
                                                              pCtx);
            // UNLOCK: release GPUs lock
            rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
        }

        serverutilReleaseClient(LOCK_ACCESS_READ, pClientEntry);

        // UNLOCK: release API lock
        rmapiLockRelease();
    }

    return rmStatus;
}

/* escape.c's unmap of a mapping it could not record. */
static void _eclipse_rm_unmap_unrecorded(
    NVOS33_PARAMETERS *pParms,
    API_SECURITY_INFO  secInfo
)
{
    NVOS34_PARAMETERS params;

    portMemSet(&params, 0, sizeof(params));
    params.hClient        = pParms->hClient;
    params.hDevice        = pParms->hDevice;
    params.hMemory        = pParms->hMemory;
    params.pLinearAddress = pParms->pLinearAddress;
    params.flags          = pParms->flags;
    Nv04UnmapMemoryWithSecInfo(&params, secInfo);
}

/*
 * escape.c's NV_CTL_DEVICE_ONLY: every RM escape this file serves is a
 * control-device call. A client that sends one on /dev/nvidia<N> gets
 * NV_ERR_INVALID_ARGUMENT, which is what nvidia.ko answers.
 */
#define ECLIPSE_CTL_DEVICE_ONLY(bCtl)          \
{                                              \
    if (!(bCtl))                               \
    {                                          \
        rmStatus = NV_ERR_INVALID_ARGUMENT;    \
        goto done;                             \
    }                                          \
}

/* escape.c's NV_ACTUAL_DEVICE_ONLY: the one escape here that is a
 * /dev/nvidia<N> call, RM_ALLOC_MEMORY, is refused on the control device. */
#define ECLIPSE_ACTUAL_DEVICE_ONLY(bCtl)       \
{                                              \
    if (bCtl)                                  \
    {                                          \
        rmStatus = NV_ERR_INVALID_ARGUMENT;    \
        goto done;                             \
    }                                          \
}

/*
 * System memory a client asks for write-combined (or write-through, or
 * write-protected) is served cached instead.
 *
 * On Linux such pages are write-combined for the CPU twice over: in the
 * client's mapping and in the kernel's own (nv_alloc_system_pages changes
 * the direct map to match). Since the CPU then never caches them, the RM
 * lets the GPU skip snooping CPU caches for them: their GPU mappings get the
 * non-coherent system aperture (memdescGetCpuCacheAttrib != CACHED), on the
 * client's side and, for what GSP maps itself (a channel's GPFIFO, USERD,
 * pushbuffers), on GSP's, which is told the coherency in the ALLOC_MEMORY
 * RPC.
 *
 * Eclipse maps every RM system allocation write-back for the CPU except an
 * uncached one (MmapContext::cpu_caching, osAllocPagesInternal), so the two
 * disagreed: the CPU wrote and read through its cache while the GPU read and
 * wrote memory behind it. A GPU semaphore release could sit unseen behind a
 * stale cache line that libcuda keeps spinning on, and the GPU could read a
 * stale GPFIFO entry or pushbuffer word, until some unrelated activity
 * evicted the line: cuMemcpyPeer's staged copies stalled for seconds or for
 * ever, and finished at once when another program kept the CPU busy.
 *
 * Asking for cached memory makes everything agree: the RM, GSP and the
 * client mapping all see write-back memory, and the GPU maps it with the
 * coherent aperture, so every access it makes is snooped. Uncached requests
 * are left alone: the kernel's mapping of them is uncached as well
 * (drivers_dma_mark_uncached), so no cache can be stale. Video memory keeps
 * whatever it asked for, as the coherency there is only the BAR mapping's.
 */
static NvU32 s_eclipse_wc_sysmem_served_cached;

/* bSysmem: the class is system memory whatever _LOCATION says. */
static NvBool _eclipse_rm_sysmem_coherency_to_cached(NvU32 *pAttr, NvBool bSysmem)
{
    NvU32 attr = *pAttr;

    if (!bSysmem && !FLD_TEST_DRF(OS32, _ATTR, _LOCATION, _PCI, attr))
        return NV_FALSE;
    if (FLD_TEST_DRF(OS32, _ATTR, _COHERENCY, _UNCACHED, attr) ||
        FLD_TEST_DRF(OS32, _ATTR, _COHERENCY, _CACHED, attr) ||
        FLD_TEST_DRF(OS32, _ATTR, _COHERENCY, _WRITE_BACK, attr))
        return NV_FALSE;

    *pAttr = FLD_SET_DRF(OS32, _ATTR, _COHERENCY, _CACHED, attr);

    s_eclipse_wc_sysmem_served_cached++;
    if (s_eclipse_wc_sysmem_served_cached == 1 ||
        (s_eclipse_wc_sysmem_served_cached % 256) == 0)
    {
        NV_PRINTF(LEVEL_ERROR,
                  "ECLIPSE-SYSMEM: system memory asked with coherency %u served cached "
                  "(GPU snoops it, as the CPU caches it): %u so far\n",
                  DRF_VAL(OS32, _ATTR, _COHERENCY, attr),
                  s_eclipse_wc_sysmem_served_cached);
    }
    return NV_TRUE;
}

/*
 * RM_ALLOC of a memory class: the attributes are in the client's
 * NV_MEMORY_ALLOCATION_PARAMS, which the RM copies in itself. The changed
 * attributes are written back to the client's copy before the call, where
 * the RM reads them from (and where it writes the attributes it allocated
 * anyway, attr being IN/OUT).
 */
static void _eclipse_rm_alloc_sysmem_cached(NvU32 hClass, NvP64 pAllocParms,
                                            NvU32 paramsSize,
                                            API_SECURITY_INFO secInfo)
{
    NV_MEMORY_ALLOCATION_PARAMS params;
    void *pUser = NvP64_VALUE(pAllocParms);

    if (hClass != NV01_MEMORY_SYSTEM && hClass != NV01_MEMORY_LOCAL_USER)
        return;
    if (secInfo.paramLocation != PARAM_LOCATION_USER || pUser == NULL)
        return;
    if (paramsSize != 0 && paramsSize != sizeof(params))
        return;
    if (os_memcpy_from_user(&params, pUser, sizeof(params)) != NV_OK)
        return;
    if (!_eclipse_rm_sysmem_coherency_to_cached(&params.attr,
                                                hClass == NV01_MEMORY_SYSTEM))
        return;
    (void) os_memcpy_to_user(pUser, &params, sizeof(params));
}

/*
 * OS descriptors.
 *
 * libcuda hands the GPU memory it allocated itself (an anonymous mmap) as an
 * NV01_MEMORY_SYSTEM_OS_DESCRIPTOR: RM_ALLOC_MEMORY on /dev/nvidia<N> names
 * the range, os_lock_user_pages pins the pages behind it, and the RM makes
 * memory of them (osCreateMemFromOsDescriptor, eclipse_rm_mem.c), which
 * keeps them pinned until it is destroyed. The two functions below are
 * escape.c's, transliterated.
 *
 * The pinning itself is the kernel's, done before the call
 * (frontend/user_pages.rs): os_lock_user_pages hands the RM what was pinned
 * for exactly this range, and answers NV_ERR_INVALID_ADDRESS for any other,
 * as Linux does for a range pin_user_pages cannot pin.
 */

/* RmCreateOsDescriptor (escape.c). Only returns errors through pApi->status. */
static void _eclipse_rm_create_os_descriptor(NVOS32_PARAMETERS *pApi, API_SECURITY_INFO secInfo)
{
    NV_STATUS rmStatus;
    NvBool writable;
    NvU32 flags = 0;
    NvU64 allocSize, pageCount, *pPteArray = NULL;
    void *pDescriptor, *pPageArray = NULL;
    NVOS32_PARAMETERS allocApi = *pApi;
    NVOS32_PARAMETERS *pAllocApi = &allocApi;

    pDescriptor = NvP64_VALUE(pApi->data.AllocOsDesc.descriptor);
    if (((NvUPtr)pDescriptor & ~os_page_mask) != 0)
    {
        rmStatus = NV_ERR_NOT_SUPPORTED;
        goto done;
    }

    // Check to prevent an NvU64 overflow
    if ((pApi->data.AllocOsDesc.limit + 1) == 0)
    {
        rmStatus = NV_ERR_INVALID_LIMIT;
        goto done;
    }

    allocSize = (pApi->data.AllocOsDesc.limit + 1);
    pageCount = (1 + ((allocSize - 1) / os_page_size));

    writable = FLD_TEST_DRF(OS32, _ATTR2, _PROTECTION_USER, _READ_WRITE, pApi->data.AllocOsDesc.attr2);

    flags = FLD_SET_DRF_NUM(_LOCK_USER_PAGES, _FLAGS, _WRITE, writable, flags);
    rmStatus = os_lock_user_pages(pDescriptor, pageCount, &pPageArray, flags);
    if (rmStatus == NV_OK)
    {
        pAllocApi->data.AllocOsDesc.descriptor = (NvP64)(NvUPtr)pPageArray;
        pAllocApi->data.AllocOsDesc.descriptorType = NVOS32_DESCRIPTOR_TYPE_OS_PAGE_ARRAY;
    }
    else if (rmStatus == NV_ERR_INVALID_ADDRESS)
    {
        rmStatus = os_lookup_user_io_memory(pDescriptor, pageCount, &pPteArray);
        if (rmStatus == NV_OK)
        {
            pAllocApi->data.AllocOsDesc.descriptor = (NvP64)(NvUPtr)pPteArray;
            pAllocApi->data.AllocOsDesc.descriptorType = NVOS32_DESCRIPTOR_TYPE_OS_IO_MEMORY;
        }
    }
    if (rmStatus != NV_OK)
        goto done;

    Nv04VidHeapControlWithSecInfo(pAllocApi, secInfo);

    pApi->status = pAllocApi->status;
    pApi->data.AllocOsDesc.hMemory = pAllocApi->data.AllocOsDesc.hMemory;

    if ((pAllocApi->status != NV_OK) &&
        (pAllocApi->data.AllocOsDesc.descriptor != NvP64_NULL))
    {
        switch (pAllocApi->data.AllocOsDesc.descriptorType)
        {
            default:
                break;
            case NVOS32_DESCRIPTOR_TYPE_OS_PAGE_ARRAY:
                os_unlock_user_pages(pageCount, pPageArray, flags);
                break;
        }
    }

done:
    if (pPteArray != NULL)
    {
        os_free_mem(pPteArray);
    }

    if (rmStatus != NV_OK)
        pApi->status = rmStatus;
}

/* RmAllocOsDescriptor (escape.c). Only returns errors through pApi->status. */
static void _eclipse_rm_alloc_os_descriptor(NVOS02_PARAMETERS *pApi, API_SECURITY_INFO secInfo)
{
    NV_STATUS rmStatus = NV_OK;
    NvU32 flags, attr, attr2;
    NVOS32_PARAMETERS *pVidHeapParams;

    if (!FLD_TEST_DRF(OS02, _FLAGS, _LOCATION, _PCI, pApi->flags) ||
        !FLD_TEST_DRF(OS02, _FLAGS, _MAPPING, _NO_MAP, pApi->flags))
    {
        rmStatus = NV_ERR_INVALID_FLAGS;
        goto done;
    }

    attr = DRF_DEF(OS32, _ATTR, _LOCATION, _PCI);

    if (FLD_TEST_DRF(OS02, _FLAGS, _COHERENCY, _CACHED, pApi->flags) ||
        FLD_TEST_DRF(OS02, _FLAGS, _COHERENCY, _WRITE_BACK, pApi->flags))
    {
        attr = FLD_SET_DRF(OS32, _ATTR, _COHERENCY, _WRITE_BACK, attr);
    }
    else if (FLD_TEST_DRF(OS02, _FLAGS, _COHERENCY, _UNCACHED, pApi->flags))
        attr = FLD_SET_DRF(OS32, _ATTR, _COHERENCY, _UNCACHED, attr);
    else {
        rmStatus = NV_ERR_INVALID_FLAGS;
        goto done;
    }

    if (FLD_TEST_DRF(OS02, _FLAGS, _PHYSICALITY, _CONTIGUOUS, pApi->flags))
        attr = FLD_SET_DRF(OS32, _ATTR, _PHYSICALITY, _CONTIGUOUS, attr);
    else
        attr = FLD_SET_DRF(OS32, _ATTR, _PHYSICALITY, _NONCONTIGUOUS, attr);

    if (FLD_TEST_DRF(OS02, _FLAGS, _GPU_CACHEABLE, _YES, pApi->flags))
        attr2 = DRF_DEF(OS32, _ATTR2, _GPU_CACHEABLE, _YES);
    else
        attr2 = DRF_DEF(OS32, _ATTR2, _GPU_CACHEABLE, _NO);

    if (FLD_TEST_DRF(OS02, _FLAGS, _MEMORY_PROTECTION, _UNPROTECTED, pApi->flags))
        attr2 = FLD_SET_DRF(OS32, _ATTR2, _MEMORY_PROTECTION, _UNPROTECTED, attr2);

    pVidHeapParams = portMemAllocNonPaged(sizeof(NVOS32_PARAMETERS));
    if (pVidHeapParams == NULL)
    {
        rmStatus = NV_ERR_NO_MEMORY;
        goto done;
    }
    portMemSet(pVidHeapParams, 0, sizeof(NVOS32_PARAMETERS));

    pVidHeapParams->hRoot = pApi->hRoot;
    pVidHeapParams->hObjectParent = pApi->hObjectParent;
    pVidHeapParams->function = NVOS32_FUNCTION_ALLOC_OS_DESCRIPTOR;

    flags = (NVOS32_ALLOC_FLAGS_MEMORY_HANDLE_PROVIDED |
             NVOS32_ALLOC_FLAGS_MAP_NOT_REQUIRED);

    if (DRF_VAL(OS02, _FLAGS, _ALLOC_USER_READ_ONLY, pApi->flags))
        attr2 = FLD_SET_DRF(OS32, _ATTR2, _PROTECTION_USER, _READ_ONLY, attr2);

    // Currently CPU-RO memory implies GPU-RO as well
    if (DRF_VAL(OS02, _FLAGS, _ALLOC_DEVICE_READ_ONLY, pApi->flags) ||
        DRF_VAL(OS02, _FLAGS, _ALLOC_USER_READ_ONLY, pApi->flags))
        attr2 = FLD_SET_DRF(OS32, _ATTR2, _PROTECTION_DEVICE, _READ_ONLY, attr2);

    pVidHeapParams->data.AllocOsDesc.hMemory = pApi->hObjectNew;
    pVidHeapParams->data.AllocOsDesc.flags = flags;
    pVidHeapParams->data.AllocOsDesc.attr = attr;
    pVidHeapParams->data.AllocOsDesc.attr2 = attr2;
    pVidHeapParams->data.AllocOsDesc.descriptor = pApi->pMemory;
    pVidHeapParams->data.AllocOsDesc.limit = pApi->limit;
    pVidHeapParams->data.AllocOsDesc.descriptorType = NVOS32_DESCRIPTOR_TYPE_VIRTUAL_ADDRESS;

    _eclipse_rm_create_os_descriptor(pVidHeapParams, secInfo);

    pApi->status = pVidHeapParams->status;

    portMemFree(pVidHeapParams);

done:
    if (rmStatus != NV_OK)
        pApi->status = rmStatus;
}

/*
 * RmUpdateDeviceMappingInfo (osapi.c), with rm_update_device_mapping_info's
 * API lock around it: the CPU mapping of `hMappable` that RM_MAP_MEMORY
 * answered `pOldCpuAddress` for, made by this process, is from now on at
 * `pNewCpuAddress`, where the client mmapped it. RM_UNMAP_MEMORY names a
 * mapping by that address.
 */
static NV_STATUS _eclipse_rm_update_device_mapping_info_locked(
    NvHandle    hClient,
    NvHandle    hDevice,
    NvHandle    hMappable,
    void       *pOldCpuAddress,
    void       *pNewCpuAddress
)
{
    NV_STATUS status;
    CLIENT_ENTRY *pClientEntry;
    RsClient *pClient;
    RsResourceRef *pMappableRef;
    RsCpuMapping *pCpuMapping;
    Device *pDevice;
    Subdevice *pSubdevice;
    NvU32 gpuMask = 0;

    status = serverAcquireClient(&g_resServ, hClient, LOCK_ACCESS_WRITE, &pClientEntry);
    if (status != NV_OK)
        return status;

    pClient = pClientEntry->pClient;

    status = deviceGetByHandle(pClient, hDevice, &pDevice);
    if (status != NV_OK)
    {
        status = subdeviceGetByHandle(pClient, hDevice, &pSubdevice);
        if (status != NV_OK)
            goto done;

        status = rmGpuGroupLockAcquire(pSubdevice->subDeviceInst,
                                       GPU_LOCK_GRP_SUBDEVICE,
                                       GPUS_LOCK_FLAGS_NONE,
                                       RM_LOCK_MODULES_GPU,
                                       &gpuMask);
        if (status != NV_OK)
            goto done;

        GPU_RES_SET_THREAD_BC_STATE(pSubdevice);
    }
    else
    {
        status = rmGpuGroupLockAcquire(pDevice->deviceInst,
                                       GPU_LOCK_GRP_DEVICE,
                                       GPUS_LOCK_FLAGS_NONE,
                                       RM_LOCK_MODULES_GPU,
                                       &gpuMask);
        if (status != NV_OK)
            goto done;

        GPU_RES_SET_THREAD_BC_STATE(pDevice);
    }

    status = clientGetResourceRef(pClient, hMappable, &pMappableRef);
    if (status != NV_OK)
        goto done;

    if ((objDynamicCastById(pMappableRef->pResource, classId(Memory)) == NULL) &&
        (objDynamicCastById(pMappableRef->pResource, classId(KernelCcuApi)) == NULL) &&
        (objDynamicCastById(pMappableRef->pResource, classId(KernelChannel)) == NULL))
    {
        status = NV_ERR_INVALID_OBJECT_HANDLE;
        goto done;
    }

    status = refFindCpuMappingWithFilter(pMappableRef,
                                         NV_PTR_TO_NvP64(pOldCpuAddress),
                                         serverutilMappingFilterCurrentUserProc,
                                         &pCpuMapping);
    if (status != NV_OK)
        goto done;

    pCpuMapping->pLinearAddress = NV_PTR_TO_NvP64(pNewCpuAddress);

done:

    if (gpuMask != 0)
        rmGpuGroupLockRelease(gpuMask, GPUS_LOCK_FLAGS_NONE);

    serverReleaseClient(&g_resServ, LOCK_ACCESS_WRITE, pClientEntry);
    return status;
}

static NV_STATUS _eclipse_rm_update_device_mapping_info(
    NvHandle    hClient,
    NvHandle    hDevice,
    NvHandle    hMemory,
    void       *pOldCpuAddress,
    void       *pNewCpuAddress
)
{
    NV_STATUS RmStatus;

    // LOCK: acquire API lock
    if ((RmStatus = rmapiLockAcquire(RMAPI_LOCK_FLAGS_READ, RM_LOCK_MODULES_GPU)) == NV_OK)
    {
        RmStatus = _eclipse_rm_update_device_mapping_info_locked(hClient,
                                                                 hDevice,
                                                                 hMemory,
                                                                 pOldCpuAddress,
                                                                 pNewCpuAddress);

        // UNLOCK: release API lock
        rmapiLockRelease();
    }

    return RmStatus;
}

static NV_STATUS _eclipse_rm_frontend_dispatch(
    NvU32 cmd,
    void *pData,
    NvU32 dataSize,
    NvBool bCtl,
    API_SECURITY_INFO secInfo,
    EclipseRmMmapContext *pMmap)
{
    NV_STATUS rmStatus = NV_ERR_GENERIC;

    switch (cmd)
    {
        case NV_ESC_RM_ALLOC:
        {
            NVOS21_PARAMETERS *pApi = pData;
            NVOS64_PARAMETERS *pApiAccess = pData;
            NvBool bAccessApi = (dataSize == sizeof(NVOS64_PARAMETERS));

            if ((dataSize != sizeof(*pApi)) &&
                (dataSize != sizeof(*pApiAccess)))
            {
                rmStatus = NV_ERR_INVALID_ARGUMENT;
                goto done;
            }

            switch (pApi->hClass)
            {
                case NV01_ROOT:
                case NV01_ROOT_CLIENT:
                case NV01_ROOT_NON_PRIV:
                {
                    ECLIPSE_CTL_DEVICE_ONLY(bCtl);

                    /* Force userspace client allocations to be the _CLIENT class. */
                    pApi->hClass = NV01_ROOT_CLIENT;
                    break;
                }
                case NV01_EVENT:
                case NV01_EVENT_OS_EVENT:
                case NV01_EVENT_KERNEL_CALLBACK:
                case NV01_EVENT_KERNEL_CALLBACK_EX:
                {
                    break;
                }
                default:
                {
                    ECLIPSE_CTL_DEVICE_ONLY(bCtl);
                    break;
                }
            }

            if (!bAccessApi)
                _eclipse_rm_alloc_sysmem_cached(pApi->hClass, pApi->pAllocParms,
                                                pApi->paramsSize, secInfo);
            else
                _eclipse_rm_alloc_sysmem_cached(pApiAccess->hClass,
                                                pApiAccess->pAllocParms,
                                                pApiAccess->paramsSize, secInfo);

            if (!bAccessApi)
            {
                Nv04AllocWithSecInfo(pApi, secInfo);
            }
            else
            {
                Nv04AllocWithAccessSecInfo(pApiAccess, secInfo);
            }
            break;
        }

        case NV_ESC_RM_FREE:
        {
            NVOS00_PARAMETERS *pApi = pData;

            if (dataSize != sizeof(*pApi))
            {
                rmStatus = NV_ERR_INVALID_ARGUMENT;
                goto done;
            }

            ECLIPSE_CTL_DEVICE_ONLY(bCtl);

            Nv01FreeWithSecInfo(pApi, secInfo);

            if (pApi->status == NV_OK &&
                pApi->hObjectOld == pApi->hRoot)
            {
                rm_client_free_os_events(pApi->hRoot);
            }

            break;
        }

        case NV_ESC_RM_CONTROL:
        {
            NVOS54_PARAMETERS *pApi = pData;

            if (dataSize != sizeof(*pApi))
            {
                rmStatus = NV_ERR_INVALID_ARGUMENT;
                goto done;
            }

            ECLIPSE_CTL_DEVICE_ONLY(bCtl);

            /*
             * escape.c's RmGetDeviceFd: these two carry a /dev/nvidia<N> fd
             * inside their parameters, and the RM then takes a reference on
             * that file. There is no file reference to hand it here yet, so
             * they are refused by name rather than run without one.
             */
            if ((pApi->cmd == NV00FD_CTRL_CMD_ATTACH_GPU) ||
                (pApi->cmd == NV00E0_CTRL_CMD_EXPORT_MEM))
            {
                rmStatus = NV_ERR_NOT_SUPPORTED;
                goto done;
            }

            Nv04ControlWithSecInfo(pApi, secInfo);
            break;
        }

        case NV_ESC_RM_DUP_OBJECT:
        {
            NVOS55_PARAMETERS *pApi = pData;

            if (dataSize != sizeof(*pApi))
            {
                rmStatus = NV_ERR_INVALID_ARGUMENT;
                goto done;
            }

            ECLIPSE_CTL_DEVICE_ONLY(bCtl);

            Nv04DupObjectWithSecInfo(pApi, secInfo);
            break;
        }

        case NV_ESC_RM_SHARE:
        {
            NVOS57_PARAMETERS *pApi = pData;

            if (dataSize != sizeof(*pApi))
            {
                rmStatus = NV_ERR_INVALID_ARGUMENT;
                goto done;
            }

            ECLIPSE_CTL_DEVICE_ONLY(bCtl);

            Nv04ShareWithSecInfo(pApi, secInfo);
            break;
        }

        case NV_ESC_RM_MAP_MEMORY:
        {
            nv_ioctl_nvos33_parameters_with_fd *pApi = pData;
            NVOS33_PARAMETERS *pParms;

            if (dataSize != sizeof(*pApi))
            {
                rmStatus = NV_ERR_INVALID_ARGUMENT;
                goto done;
            }

            pParms = &pApi->params;

            ECLIPSE_CTL_DEVICE_ONLY(bCtl);

            /* A caller that cannot record the mapping must not have it made. */
            if (pMmap == NULL)
            {
                rmStatus = NV_ERR_NOT_SUPPORTED;
                goto done;
            }

            // Don't allow userspace to override the caching type
            pParms->flags = FLD_SET_DRF(OS33, _FLAGS, _CACHING_TYPE, _DEFAULT, pParms->flags);
            Nv04MapMemoryWithSecInfo(pParms, secInfo);

            if (pParms->status == NV_OK)
            {
                pParms->status = _eclipse_rm_create_mmap_context(pParms->hClient,
                                 pParms->hDevice, pParms->hMemory,
                                 pParms->pLinearAddress, pParms->length, pMmap);
                if (pParms->status != NV_OK)
                {
                    portMemSet(pMmap, 0, sizeof(*pMmap));
                    _eclipse_rm_unmap_unrecorded(pParms, secInfo);
                }
            }
            break;
        }

        case NV_ESC_RM_UNMAP_MEMORY:
        {
            NVOS34_PARAMETERS *pApi = pData;

            if (dataSize != sizeof(*pApi))
            {
                rmStatus = NV_ERR_INVALID_ARGUMENT;
                goto done;
            }

            ECLIPSE_CTL_DEVICE_ONLY(bCtl);

            Nv04UnmapMemoryWithSecInfo(pApi, secInfo);
            break;
        }

        case NV_ESC_RM_ALLOC_MEMORY:
        {
            nv_ioctl_nvos02_parameters_with_fd *pApi;
            NVOS02_PARAMETERS *pParms;

            if (dataSize != sizeof(*pApi))
            {
                rmStatus = NV_ERR_INVALID_ARGUMENT;
                goto done;
            }

            pApi = pData;
            pParms = &pApi->params;

            ECLIPSE_ACTUAL_DEVICE_ONLY(bCtl);

            /*
             * The other classes are Nv01AllocMemoryWithSecInfo, and system
             * memory to be mapped at once also has its mapping recorded on
             * the file the payload's fd names, which this call cannot do
             * yet. They are refused by name rather than half served.
             */
            if (pParms->hClass != NV01_MEMORY_SYSTEM_OS_DESCRIPTOR)
            {
                rmStatus = NV_ERR_NOT_SUPPORTED;
                goto done;
            }

            _eclipse_rm_alloc_os_descriptor(pParms, secInfo);
            break;
        }

        case NV_ESC_RM_VID_HEAP_CONTROL:
        {
            NVOS32_PARAMETERS *pApi = pData;

            if (dataSize != sizeof(*pApi))
            {
                rmStatus = NV_ERR_INVALID_ARGUMENT;
                goto done;
            }

            ECLIPSE_CTL_DEVICE_ONLY(bCtl);

            /* escape.c: OS descriptor goes through RmCreateOsDescriptor;
             * every other heap function is Nv04VidHeapControlWithSecInfo
             * (cuMemAlloc's ALLOC_SIZE among them). */
            if (pApi->function == NVOS32_FUNCTION_ALLOC_SIZE)
                (void) _eclipse_rm_sysmem_coherency_to_cached(
                           &pApi->data.AllocSize.attr, NV_FALSE);
            else if (pApi->function == NVOS32_FUNCTION_ALLOC_SIZE_RANGE)
                (void) _eclipse_rm_sysmem_coherency_to_cached(
                           &pApi->data.AllocSizeRange.attr, NV_FALSE);

            if (pApi->function == NVOS32_FUNCTION_ALLOC_OS_DESCRIPTOR)
                _eclipse_rm_create_os_descriptor(pApi, secInfo);
            else
                Nv04VidHeapControlWithSecInfo(pApi, secInfo);

            break;
        }

        case NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO:
        {
            NVOS56_PARAMETERS *pApi = pData;
            void *pOldCpuAddress;
            void *pNewCpuAddress;

            if (dataSize != sizeof(*pApi))
            {
                rmStatus = NV_ERR_INVALID_ARGUMENT;
                goto done;
            }

            ECLIPSE_CTL_DEVICE_ONLY(bCtl);

            pOldCpuAddress = NvP64_VALUE(pApi->pOldCpuAddress);
            pNewCpuAddress = NvP64_VALUE(pApi->pNewCpuAddress);

            pApi->status = _eclipse_rm_update_device_mapping_info(pApi->hClient,
                                                                  pApi->hDevice,
                                                                  pApi->hMemory,
                                                                  pOldCpuAddress,
                                                                  pNewCpuAddress);
            break;
        }

        default:
        {
            rmStatus = NV_ERR_NOT_SUPPORTED;
            goto done;
        }
    }

    rmStatus = NV_OK;
done:
    return rmStatus;
}

/*
 * OS events.
 *
 * A client registers an fd of its own with ALLOC_OS_EVENT and then
 * allocates an NV01_EVENT_OS_EVENT whose data is that fd number;
 * osUserHandleToKernelPtr trades the number for the registration, which the
 * RM keeps in the notification's Data. The registrations and the queue each
 * fd keeps are Rust's (frontend/events.rs and the kernel side). What is here
 * is os.c's half: the walk over an object's notifications, which decides
 * which of them an RM event reaches and with what, and hands each OS event
 * that fires to eclipse_rm_frontend_post_event. That looks the registration
 * up and queues the event, or drops it if the client has freed it.
 *
 * Linux also runs the kernel callbacks from here (NV01_EVENT_KERNEL_CALLBACK
 * and _EX). This port never has, and the RM registers some of its own on
 * every boot (mem_mgr.c, mem_utils.c, kern_disp.c), so running them now
 * would change what the RM does with the hatch off. They are still not run.
 *
 * The RM calls these with the RM gate held (frontend.rs), like everything
 * else in it.
 */

/*
 * osNotifyEvent (os.c). Answers NV_OK whatever the notification's type:
 * that is what this port always answered, and timer.c, kernel_gsp.c and
 * event.c act on it. Linux answers NV_ERR_GENERIC for a type it does not
 * know.
 */
NV_STATUS osNotifyEvent(
    OBJGPU             *pGpu,
    PEVENTNOTIFICATION  NotifyEvent,
    NvU32               Method,
    NvU32               Data,
    NV_STATUS           Status
)
{
    (void) pGpu;
    (void) Method;
    (void) Data;
    (void) Status;

    if ((NotifyEvent != NULL) && (NotifyEvent->NotifyType == NV01_EVENT_OS_EVENT))
    {
        eclipse_rm_frontend_post_event(NotifyEvent->Data,
                                       NotifyEvent->hEvent,
                                       NotifyEvent->NotifyIndex,
                                       0, 0,
                                       NotifyEvent->bEventDataRequired);
    }

    return NV_OK;
}

/* osEventNotificationWithInfo (os.c). */
NV_STATUS osEventNotificationWithInfo
(
    OBJGPU   *pGpu,
    PEVENTNOTIFICATION pNotifyEvent,
    NvU32 notifyIndex,
    NvU32 info32,
    NvU16 info16,
    void * pEventData,
    NvU32 eventDataSize
)
{
    (void) pGpu;
    (void) pEventData;
    (void) eventDataSize;

    // walk this object's event list and find any matches for this specific notify
    for (; pNotifyEvent; pNotifyEvent = pNotifyEvent->Next)
    {
        // notifyIndex must match if request isn't for all
        if ((notifyIndex != OS_EVENT_NOTIFICATION_INDEX_ALL) &&
            (pNotifyEvent->NotifyIndex != notifyIndex))
        {
            continue;
        }

        switch (pNotifyEvent->NotifyType)
        {
            case NV_EVENT_BUFFER_BIND:
            case NV01_EVENT_WIN32_EVENT:
            {
                eclipse_rm_frontend_post_event(pNotifyEvent->Data,
                                               pNotifyEvent->hEvent,
                                               pNotifyEvent->NotifyIndex,
                                               info32, info16,
                                               pNotifyEvent->bEventDataRequired);
                break;
            }

            default:
                break;
        }
    }

    return NV_OK;
}

/* osEventNotification (os.c). */
NV_STATUS osEventNotification
(
    OBJGPU   *pGpu,
    PEVENTNOTIFICATION pNotifyEvent,
    NvU32 notifyIndex,
    void * pEventData,
    NvU32 eventDataSize
)
{
    return osEventNotificationWithInfo(pGpu, pNotifyEvent, notifyIndex, 0, 0,
                                       pEventData, eventDataSize);
}

/* osObjectEventNotification (os.c). */
NV_STATUS osObjectEventNotification
(
    NvHandle            hClient,
    NvHandle            hObject,
    NvU32               hClass,
    PEVENTNOTIFICATION  pNotifyEvent,
    NvU32               notifyIndex,
    void                *pEventData,
    NvU32               eventDataSize
)
{
    (void) hClient;
    (void) hObject;
    (void) hClass;
    (void) pEventData;
    (void) eventDataSize;

    // walk this object's event list and find any matches for this specific notify
    for (; pNotifyEvent; pNotifyEvent = pNotifyEvent->Next)
    {
        // notifyIndex must match if request isn't for all
        if ((notifyIndex != OS_EVENT_NOTIFICATION_INDEX_ALL) &&
            (pNotifyEvent->NotifyIndex != notifyIndex))
        {
            continue;
        }

        if (pNotifyEvent->NotifyType == NV01_EVENT_OS_EVENT)
        {
            eclipse_rm_frontend_post_event(pNotifyEvent->Data,
                                           pNotifyEvent->hEvent,
                                           pNotifyEvent->NotifyIndex,
                                           0, 0,
                                           pNotifyEvent->bEventDataRequired);
        }
    }

    return NV_OK;
}

/*
 * Client tokens.
 *
 * os.c's four security-token functions, transliterated. When a user-mode
 * caller allocates a root client, rmclientConstruct caches two tokens on it
 * (PDB_PROP_SYS_VALIDATE_CLIENT_HANDLE, on by default): a security token,
 * the euid and pid that osValidateClientTokens later checks callers
 * against, and a uid token that _registerUserInfo files the client's user
 * under. The RM's own kernel clients skip both, and they were the only
 * clients until /dev/nvidiactl, so the stubs that stood in os_boundary.rs
 * answered NULL and nothing noticed. With /dev/nvidiactl, _registerUserInfo
 * refused that NULL uid token with NV_ERR_INVALID_ARGUMENT, every root
 * client a user-mode caller asked for failed, admin or not, and NVML
 * reported "Failed to initialize NVML: Unknown Error".
 *
 * The RM frees these tokens with portMemFree, so they are allocated here
 * with portMemAllocNonPaged and not on the Rust side.
 *
 * os_get_euid and os_get_current_process answer 0 for every caller for now,
 * so every client carries the same token and osValidateClientTokens never
 * refuses one. What keeps one open /dev/nvidiactl off another's clients is
 * the OS-info check rmclientValidate makes instead, under
 * PDB_PROP_SYS_VALIDATE_CLIENT_HANDLE_STRICT (also on by default), against
 * the clientOSInfo every call here carries.
 */
typedef struct
{
    NvU32 euid;
    NvU32 pid;
} TOKEN_USER, *PTOKEN_USER;

PSECURITY_TOKEN osGetSecurityToken(void)
{
    TOKEN_USER *pTokenUser;

    pTokenUser = portMemAllocNonPaged(sizeof(TOKEN_USER));
    if (pTokenUser == NULL)
    {
        return NULL;
    }
    if (os_get_euid(&pTokenUser->euid) != NV_OK)
    {
        portMemFree(pTokenUser);
        return NULL;
    }

    pTokenUser->pid = os_get_current_process();

    return (PSECURITY_TOKEN)pTokenUser;
}

PUID_TOKEN osGetCurrentUidToken(void)
{
    NvU32 *pUidToken;

    pUidToken = portMemAllocNonPaged(sizeof(NvU32));
    if (pUidToken == NULL)
    {
        return NULL;
    }
    if (os_get_euid(pUidToken) != NV_OK)
    {
        portMemFree(pUidToken);
        return NULL;
    }

    return (PUID_TOKEN)pUidToken;
}

/* NV_OK when either the euid or the pid matches, as on Linux. */
NV_STATUS osValidateClientTokens(
    PSECURITY_TOKEN pClientSecurityToken,
    PSECURITY_TOKEN pCurrentSecurityToken)
{
    PTOKEN_USER pClientTokenUser = (PTOKEN_USER)pClientSecurityToken;
    PTOKEN_USER pCurrentTokenUser = (PTOKEN_USER)pCurrentSecurityToken;

    if ((pClientTokenUser == NULL) || (pCurrentTokenUser == NULL))
    {
        return NV_ERR_INVALID_POINTER;
    }

    if ((pClientTokenUser->euid != pCurrentTokenUser->euid) &&
        (pClientTokenUser->pid != pCurrentTokenUser->pid))
    {
        return NV_ERR_INVALID_CLIENT;
    }

    return NV_OK;
}

NvBool osUidTokensEqual(PUID_TOKEN pUidToken1, PUID_TOKEN pUidToken2)
{
    NvU32 *pTokenUser1 = (NvU32 *)pUidToken1;
    NvU32 *pTokenUser2 = (NvU32 *)pUidToken2;

    NV_ASSERT_OR_RETURN((pTokenUser1 != NULL), NV_FALSE);
    NV_ASSERT_OR_RETURN((pTokenUser2 != NULL), NV_FALSE);

    return (*pTokenUser1 == *pTokenUser2) ? NV_TRUE : NV_FALSE;
}

/* The security info of a user-mode client's call, as RmIoctl builds it. */
static API_SECURITY_INFO _eclipse_rm_frontend_sec_info(void *pOsInfo, NvU32 bAdmin)
{
    API_SECURITY_INFO secInfo;

    portMemSet(&secInfo, 0, sizeof(secInfo));
    secInfo.privLevel = bAdmin ? RS_PRIV_LEVEL_USER_ROOT : RS_PRIV_LEVEL_USER;
    secInfo.paramLocation = PARAM_LOCATION_USER;
    secInfo.pProcessToken = NULL;
    secInfo.gpuOsInfo = NULL;
    secInfo.clientOSInfo = pOsInfo;
    return secInfo;
}

/*
 * One RM escape from a user-mode client. `pData` is the kernel copy of the
 * ioctl payload (the kernel side copied it in and copies it back out, like
 * nvidia_ioctl); pointers INSIDE it are still user pointers, which the RM
 * reaches through os_memcpy_from_user. `pOsInfo` identifies the open
 * /dev/nvidiactl: every client allocated through it is filed under it, and
 * eclipse_rm_frontend_release frees them when it closes.
 *
 * `pMmap` is where RM_MAP_MEMORY leaves the mapping it made, for the kernel
 * side to record (bValid set only then). A caller with nowhere to record one
 * passes NULL, and RM_MAP_MEMORY is then refused before anything is mapped.
 *
 * The return value is the escape's own status (NV_OK = the payload's
 * `status` field carries the RM's answer), exactly as RmIoctl's.
 */
NV_STATUS eclipse_rm_frontend_escape(
    NvU32 cmd,
    void *pData,
    NvU32 dataSize,
    void *pOsInfo,
    NvU32 bCtl,
    NvU32 bAdmin,
    EclipseRmMmapContext *pMmap)
{
    NV_STATUS rmStatus;
    THREAD_STATE_NODE threadState;
    API_SECURITY_INFO secInfo;

    if ((pData == NULL) || (pOsInfo == NULL))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }

    if (pMmap != NULL)
    {
        portMemSet(pMmap, 0, sizeof(*pMmap));
    }

    secInfo = _eclipse_rm_frontend_sec_info(pOsInfo, bAdmin);

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);

    rmStatus = gpumgrThreadEnableExpandedGpuVisibility();
    if (rmStatus == NV_OK)
    {
        s_curCmd = cmd;
        s_curWhat = _eclipse_rm_frontend_what(cmd, pData, dataSize);
        s_bInCall = NV_TRUE;
        rmStatus = _eclipse_rm_frontend_dispatch(cmd, pData, dataSize,
                                                 bCtl ? NV_TRUE : NV_FALSE,
                                                 secInfo, pMmap);
        /* A window this call left unused goes with it (see s_pending). */
        s_pending.bValid = NV_FALSE;
        s_bInCall = NV_FALSE;
        gpumgrThreadDisableExpandedGpuVisibility();
    }

    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return rmStatus;
}

/*
 * The kernel side could not record the mapping RM_MAP_MEMORY just made on
 * the file the client named (nv_add_mapping_context_to_file failed): what
 * escape.c does when rm_create_mmap_context fails, with `why` as the call's
 * status. `pData` is that RM_MAP_MEMORY's payload, as the escape left it.
 */
void eclipse_rm_frontend_map_unrecorded(
    void *pData,
    NvU32 dataSize,
    void *pOsInfo,
    NvU32 bAdmin,
    NV_STATUS why)
{
    nv_ioctl_nvos33_parameters_with_fd *pApi = pData;
    THREAD_STATE_NODE threadState;

    if ((pData == NULL) || (pOsInfo == NULL) || (dataSize != sizeof(*pApi)))
    {
        return;
    }

    pApi->params.status = why;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    if (gpumgrThreadEnableExpandedGpuVisibility() == NV_OK)
    {
        _eclipse_rm_unmap_unrecorded(&pApi->params,
                                     _eclipse_rm_frontend_sec_info(pOsInfo, bAdmin));
        gpumgrThreadDisableExpandedGpuVisibility();
    }
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
}

/*
 * The close of one /dev/nvidiactl: osapi.c's RmFreeUnusedClients, which
 * rm_cleanup_file_private runs under the API lock. Every client filed under
 * `pOsInfo` is disabled and then freed with the whole tree under it, so a
 * process that dies without RM_FREE leaves nothing behind in the RM.
 *
 * Linux may defer the actual free to a work item
 * (bUseDeferredClientListFree); Eclipse has no RM work queue to defer to, so
 * it frees immediately, which is the `!bUseDeferredClientListFree` branch.
 */
void eclipse_rm_frontend_release(void *pOsInfo)
{
    THREAD_STATE_NODE threadState;
    NvHandle *pClientList = NULL;
    NvU32 numClients = 0;
    RM_API *pRmApi;
    NV_STATUS status;

    if (pOsInfo == NULL)
    {
        return;
    }

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    if (gpumgrThreadEnableExpandedGpuVisibility() != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return;
    }

    if (rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_OSAPI) == NV_OK)
    {
        status = rmapiGetClientHandlesFromOSInfo(pOsInfo, &pClientList, &numClients);
        if ((status == NV_OK) && (numClients != 0))
        {
            pRmApi = rmapiGetInterface(RMAPI_API_LOCK_INTERNAL);
            pRmApi->DisableClients(pRmApi, pClientList, numClients);
            serverFreeDisabledClients(&g_resServ, RM_LOCK_STATES_API_LOCK_ACQUIRED, 0);
        }
        if (pClientList != NULL)
        {
            portMemFree(pClientList);
        }
        rmapiLockRelease();
    }

    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
}

/*
 * NV_VERSION_STRING of the RM this kernel carries. CHECK_VERSION_STR
 * compares the user-mode driver's string against it; the comparison itself
 * is in Rust (frontend.rs), where it can be tested without the RM.
 */
const char *eclipse_rm_frontend_version(void)
{
    return NV_VERSION_STRING;
}

/*
 * The RM's id for a GPU (pGpu->gpuId, gpuGenerate32BitId of its PCI
 * location), which CARD_INFO reports and ATTACH_GPUS_TO_FD and the
 * NV0000 GPU controls take back. NV0000_CTRL_GPU_INVALID_ID when the
 * instance names no GPU.
 */
NvU32 eclipse_rm_frontend_gpu_id(NvU32 gpuInstance)
{
    THREAD_STATE_NODE threadState;
    OBJGPU *pGpu;
    NvU32 gpuId = NV0000_CTRL_GPU_INVALID_ID;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    if (gpumgrThreadEnableExpandedGpuVisibility() == NV_OK)
    {
        pGpu = gpumgrGetGpu(gpuInstance);
        if (pGpu != NULL)
        {
            gpuId = pGpu->gpuId;
        }
        gpumgrThreadDisableExpandedGpuVisibility();
    }
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return gpuId;
}

/*
 * The binary UUID of a GPU (RM_SHA1_GID_SIZE bytes into pUuid): the one
 * NV2080_CTRL_CMD_GPU_GET_GID_INFO answers with _TYPE_SHA1 | _FORMAT_BINARY,
 * which is what libcuda names the GPU by in UVM_REGISTER_GPU. The read of
 * RmGetGpuUuidRaw (osapi.c), whose PBI half does not apply here, under the
 * same API lock. NV_ERR_GPU_UUID_NOT_FOUND when the instance names no GPU.
 */
NV_STATUS eclipse_rm_frontend_gpu_uuid(NvU32 gpuInstance, NvU8 *pUuid)
{
    THREAD_STATE_NODE threadState;
    OBJGPU *pGpu;
    NV_STATUS status = NV_ERR_GPU_UUID_NOT_FOUND;
    NvU32 gidFlags = DRF_DEF(2080_GPU_CMD, _GPU_GET_GID_FLAGS, _TYPE, _SHA1)
                   | DRF_DEF(2080_GPU_CMD, _GPU_GET_GID_FLAGS, _FORMAT, _BINARY);

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    if (gpumgrThreadEnableExpandedGpuVisibility() == NV_OK)
    {
        pGpu = gpumgrGetGpu(gpuInstance);
        if ((pGpu != NULL) &&
            (rmapiLockAcquire(RMAPI_LOCK_FLAGS_READ, RM_LOCK_MODULES_OSAPI) == NV_OK))
        {
            status = gpuGetGidInfo(pGpu, NULL, NULL, gidFlags);
            if ((status == NV_OK) && !pGpu->gpuUuid.isInitialized)
            {
                status = NV_ERR_GPU_UUID_NOT_FOUND;
            }
            if (status == NV_OK)
            {
                portMemCopy(pUuid, RM_SHA1_GID_SIZE, pGpu->gpuUuid.uuid, RM_SHA1_GID_SIZE);
            }
            rmapiLockRelease();
        }
        gpumgrThreadDisableExpandedGpuVisibility();
    }
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * UVM.
 *
 * On Linux, UVM_REGISTER_GPU_VASPACE hands a client's FERMI_VASPACE_A to
 * nvidia-uvm.ko, which from then on owns its page tables: libcuda allocated
 * it IS_EXTERNALLY_OWNED, so the RM never writes a PTE in it, and every GPU
 * mapping CUDA makes there is UVM's (UVM_MAP_EXTERNAL_ALLOCATION). Eclipse
 * has no UVM page-table code, so the kernel side
 * (linux-object/src/fs/devfs/nvidia_uvm.rs) clears that flag, and page
 * faulting with it, when the VA space is allocated, and the RM keeps its
 * page tables. Each UVM mapping becomes what an RM client would do for
 * itself: an NV50_MEMORY_VIRTUAL at the fixed address UVM was given, and an
 * RM map of the memory into it, nv_gpu_ops.c's nvGpuOpsAllocVirtual and
 * nvGpuOpsMapGpuMemory. Freeing the virtual object unmaps it.
 *
 * Those calls are made as the user: in the client the user named, under the
 * open of /dev/nvidiactl that made it (`pOsInfo`, which the RM checks the
 * client against), with the user's privilege, and with the parameters in
 * kernel memory, which is what UVM's own dups through a kernel client come
 * to without the second client.
 *
 * A semaphore pool (UVM_ALLOC_SEMAPHORE_POOL) is memory UVM allocates
 * itself, at one address for the CPU and every GPU. Its pages are the
 * kernel's; for each GPU VA space they are lent to the RM as a physical
 * NV01_MEMORY_SYSTEM_OS_DESCRIPTOR in that space's client
 * (eclipse_rm_frontend_uvm_pages), which is mapped like any other memory.
 *
 * A SKED reflected range (UVM_MAP_DYNAMIC_PARALLELISM_REGION) is one PTE
 * UVM writes with no memory behind it; here it is video memory of the
 * client's mapped with that PTE's kind (eclipse_rm_frontend_uvm_sked).
 */

static API_SECURITY_INFO _eclipse_rm_frontend_uvm_sec_info(void *pOsInfo, NvU32 bAdmin)
{
    API_SECURITY_INFO secInfo = _eclipse_rm_frontend_sec_info(pOsInfo, bAdmin);

    secInfo.paramLocation = PARAM_LOCATION_KERNEL;
    return secInfo;
}

static NV_STATUS _eclipse_rm_frontend_uvm_va_space_locked(
    RmClient *pRmClient,
    void     *pOsInfo,
    NvHandle  hVaSpace,
    NvU32     gpuInstance,
    NvHandle *phDevice)
{
    RsResourceRef *pResourceRef;
    Device *pDevice;
    NV_STATUS status;

    /* Only a client made through the caller's own open of /dev/nvidiactl. */
    if (pRmClient->pOSInfo != pOsInfo)
    {
        return NV_ERR_INVALID_CLIENT;
    }

    status = clientGetResourceRef(staticCast(pRmClient, RsClient), hVaSpace, &pResourceRef);
    if (status != NV_OK)
    {
        return status;
    }

    if ((dynamicCast(pResourceRef->pResource, VaSpaceApi) == NULL) ||
        (pResourceRef->pParentRef == NULL))
    {
        return NV_ERR_INVALID_OBJECT;
    }

    pDevice = dynamicCast(pResourceRef->pParentRef->pResource, Device);
    if (pDevice == NULL)
    {
        return NV_ERR_INVALID_OBJECT;
    }

    if (GPU_RES_GET_GPU(pDevice)->gpuInstance != gpuInstance)
    {
        return NV_ERR_INVALID_DEVICE;
    }

    *phDevice = pResourceRef->pParentRef->hResource;
    return NV_OK;
}

/*
 * UVM_REGISTER_GPU_VASPACE's check of what it is handed: `hVaSpace` must be
 * a FERMI_VASPACE_A of `hClient`, a client made through `pOsInfo`, on the
 * GPU `gpuInstance` names. The device it hangs from, which the mappings are
 * made under, goes to `phDevice`.
 */
NV_STATUS eclipse_rm_frontend_uvm_va_space(
    void     *pOsInfo,
    NvHandle  hClient,
    NvHandle  hVaSpace,
    NvU32     gpuInstance,
    NvHandle *phDevice)
{
    THREAD_STATE_NODE threadState;
    NV_STATUS status;

    if ((pOsInfo == NULL) || (phDevice == NULL))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status == NV_OK)
    {
        status = rmapiLockAcquire(RMAPI_LOCK_FLAGS_READ, RM_LOCK_MODULES_OSAPI);
        if (status == NV_OK)
        {
            CLIENT_ENTRY *pClientEntry;
            RmClient *pRmClient;

            if (serverutilAcquireClient(hClient, LOCK_ACCESS_READ, &pClientEntry,
                                        &pRmClient) != NV_OK)
            {
                status = NV_ERR_INVALID_CLIENT;
            }
            else
            {
                status = _eclipse_rm_frontend_uvm_va_space_locked(pRmClient, pOsInfo,
                                                                  hVaSpace, gpuInstance,
                                                                  phDevice);
                serverutilReleaseClient(LOCK_ACCESS_READ, pClientEntry);
            }
            rmapiLockRelease();
        }
        gpumgrThreadDisableExpandedGpuVisibility();
    }
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * One GPU's half of UVM_MAP_EXTERNAL_ALLOCATION: `length` bytes of
 * `hMemory` from `offset`, at GPU virtual address `base` of `hVaSpace`
 * (under `hDevice`, both of `hClient`). The NV50_MEMORY_VIRTUAL that holds
 * the mapping goes to `phVirtual`; freeing it unmaps it. Nothing is left
 * behind on failure.
 *
 * A range that is not 64 KiB aligned at both ends (UVM only asks for 4 KiB)
 * is mapped with 4 KiB pages; any other with the RM's default, as
 * nvGpuOpsMapGpuMemory does.
 */
/*
 * What the last failed eclipse_rm_frontend_uvm_map was asked and where it
 * stopped, with the GPU VA space's ranges: the virtual allocation of a
 * mapping is at a fixed address (UVM's, which is the CPU's), and the RM
 * turns every reason it cannot place one there (outside the VA space, on
 * the RM's internal range or the GSP's split range, on something already
 * there) into one NV_ERR_INSUFFICIENT_RESOURCES. The kernel side logs this
 * with the failure (eclipse_rm_frontend_uvm_map_failure).
 */
typedef struct
{
    NvU32 stage;          /* 1 the virtual allocation, 2 the map, 3 a moved address */
    NvU32 status;
    NvU32 bSmallPages;
    NvU32 bRanges;        /* the VA space was found and the ranges are filled */
    NvU64 base;
    NvU64 length;
    NvU64 offset;
    NvU64 vasStart;
    NvU64 vasLimit;
    NvU64 vaStartInternal;
    NvU64 vaLimitInternal;
    NvU64 vaStartServerRMOwned;
    NvU64 vaLimitServerRMOwned;
} EclipseUvmMapFailure;

static EclipseUvmMapFailure s_mapFailure;
static NvBool s_bMapFailure = NV_FALSE;

/* The VA space's ranges into `pOut`, under the API lock the caller holds. */
static void _eclipse_rm_frontend_uvm_va_ranges(NvHandle hClient, NvHandle hVaSpace,
                                               EclipseUvmMapFailure *pOut)
{
    CLIENT_ENTRY *pClientEntry;
    RmClient *pRmClient;
    RsResourceRef *pResourceRef;
    VaSpaceApi *pVaSpaceApi;
    OBJVASPACE *pVAS;
    OBJGVASPACE *pGVAS;

    if (serverutilAcquireClient(hClient, LOCK_ACCESS_READ, &pClientEntry, &pRmClient) != NV_OK)
    {
        return;
    }
    if ((clientGetResourceRef(staticCast(pRmClient, RsClient), hVaSpace, &pResourceRef) == NV_OK) &&
        ((pVaSpaceApi = dynamicCast(pResourceRef->pResource, VaSpaceApi)) != NULL) &&
        ((pVAS = pVaSpaceApi->pVASpace) != NULL))
    {
        pOut->vasStart = pVAS->vasStart;
        pOut->vasLimit = pVAS->vasLimit;
        pGVAS = dynamicCast(pVAS, OBJGVASPACE);
        if (pGVAS != NULL)
        {
            pOut->vaStartInternal = pGVAS->vaStartInternal;
            pOut->vaLimitInternal = pGVAS->vaLimitInternal;
            pOut->vaStartServerRMOwned = pGVAS->vaStartServerRMOwned;
            pOut->vaLimitServerRMOwned = pGVAS->vaLimitServerRMOwned;
        }
        pOut->bRanges = NV_TRUE;
    }
    serverutilReleaseClient(LOCK_ACCESS_READ, pClientEntry);
}

/* The last failure eclipse_rm_frontend_uvm_map recorded, once: NV_TRUE when
 * there was one to copy to `pOut`. */
NvU32 eclipse_rm_frontend_uvm_map_failure(EclipseUvmMapFailure *pOut)
{
    if ((pOut == NULL) || !s_bMapFailure)
    {
        return NV_FALSE;
    }
    *pOut = s_mapFailure;
    s_bMapFailure = NV_FALSE;
    return NV_TRUE;
}

/*
 * `length` bytes of `hMemory` from `offset` mapped at `base`; with no memory
 * (NV01_NULL_OBJECT), a sparse range (UVM_MAP_EXTERNAL_SPARSE): the virtual
 * allocation alone, which the RM makes sparse as it is made
 * (gvaspaceAlloc), so a read there is zeroes and a write goes nowhere.
 * Either way freeing `*phVirtual` undoes it.
 *
 * With `piece`, one mapping for each part of the range between multiples of
 * it, for eclipse_rm_frontend_uvm_move to take one at a time. Taking a part
 * of a mapping makes the RM describe what is left of it with a new list of
 * its pages (virtmemUnmapFrom), a child of the old one, which stays until the
 * last child goes: a GiB moved a block at a time from a single mapping held
 * hundreds of MiB of such lists in the kernel's heap.
 */
NV_STATUS eclipse_rm_frontend_uvm_map(
    void     *pOsInfo,
    NvU32     bAdmin,
    NvHandle  hClient,
    NvHandle  hDevice,
    NvHandle  hVaSpace,
    NvHandle  hMemory,
    NvU64     offset,
    NvU64     base,
    NvU64     length,
    NvU32     bReadOnly,
    NvU32     gpuCaching,
    NvU64     piece,
    NvHandle *phVirtual)
{
    THREAD_STATE_NODE threadState;
    API_SECURITY_INFO secInfo;
    NV_MEMORY_ALLOCATION_PARAMS allocParams;
    NVOS46_PARAMETERS mapParams;
    RM_API *pRmApi = rmapiGetInterface(RMAPI_EXTERNAL);
    NvHandle hVirtual = NV01_NULL_OBJECT;
    NvBool bSmallPages = !NV_IS_ALIGNED64(base, RM_PAGE_SIZE_64K) ||
                         !NV_IS_ALIGNED64(length, RM_PAGE_SIZE_64K);
    NV_STATUS status;

    if ((pOsInfo == NULL) || (phVirtual == NULL))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }

    secInfo = _eclipse_rm_frontend_uvm_sec_info(pOsInfo, bAdmin);

    portMemSet(&allocParams, 0, sizeof(allocParams));
    allocParams.owner = hClient;
    allocParams.type = NVOS32_TYPE_IMAGE;
    allocParams.flags = NVOS32_ALLOC_FLAGS_VIRTUAL |
                        NVOS32_ALLOC_FLAGS_FIXED_ADDRESS_ALLOCATE;
    allocParams.attr = bSmallPages ? DRF_DEF(OS32, _ATTR, _PAGE_SIZE, _4KB)
                                   : DRF_DEF(OS32, _ATTR, _PAGE_SIZE, _DEFAULT);
    /*
     * The RM aligns a virtual allocation to the compression page size too
     * (64 KiB on Turing, gvaspaceApplyDefaultAlignment) unless told the
     * alignment, and a fixed address below that alignment is then nowhere to
     * be placed: NV_ERR_INSUFFICIENT_RESOURCES. Memory mapped here is never
     * compressed, so 4 KiB pages need only 4 KiB alignment, as UVM asks
     * (nvGpuOpsAllocVirtual): cuMemHostRegister of malloc'd memory is.
     */
    if (bSmallPages)
    {
        allocParams.flags |= NVOS32_ALLOC_FLAGS_ALIGNMENT_FORCE;
        allocParams.alignment = RM_PAGE_SIZE;
    }
    if (hMemory == NV01_NULL_OBJECT)
    {
        allocParams.flags |= NVOS32_ALLOC_FLAGS_SPARSE;
    }
    allocParams.offset = base;
    allocParams.size = length;
    allocParams.hVASpace = hVaSpace;

    portMemSet(&mapParams, 0, sizeof(mapParams));
    mapParams.hClient = hClient;
    mapParams.hDevice = hDevice;
    mapParams.hMemory = hMemory;
    mapParams.flags = (bReadOnly ? DRF_DEF(OS46, _FLAGS, _ACCESS, _READ_ONLY)
                                 : DRF_DEF(OS46, _FLAGS, _ACCESS, _READ_WRITE)) |
                      DRF_DEF(OS46, _FLAGS, _CACHE_SNOOP, _ENABLE) |
                      (bSmallPages ? DRF_DEF(OS46, _FLAGS, _PAGE_SIZE, _4KB)
                                   : DRF_DEF(OS46, _FLAGS, _PAGE_SIZE, _DEFAULT));
    /*
     * UvmGpuCachingType, as nvGpuOpsGetExternalAllocPtes takes it: 1
     * (ForceUncached) maps volatile, 2 (ForceCached) cached, and the default
     * leaves it to the memory. libcuda forces uncached the semaphores one GPU
     * releases and another acquires; cached, the release waits in the first
     * GPU's L2 and the second never sees it.
     */
    if (gpuCaching == 1)
        mapParams.flags |= DRF_DEF(OS46, _FLAGS, _GPU_CACHEABLE, _NO);
    else if (gpuCaching == 2)
        mapParams.flags |= DRF_DEF(OS46, _FLAGS, _GPU_CACHEABLE, _YES);

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status == NV_OK)
    {
        status = pRmApi->AllocWithSecInfo(pRmApi, hClient, hDevice, &hVirtual,
                                          NV50_MEMORY_VIRTUAL,
                                          NV_PTR_TO_NvP64(&allocParams),
                                          sizeof(allocParams),
                                          RMAPI_ALLOC_FLAGS_NONE, NvP64_NULL,
                                          &secInfo);
        NvU32 stage = (status != NV_OK) ? 1 : 0;
        if ((status == NV_OK) && (allocParams.offset != base))
        {
            status = NV_ERR_INVALID_STATE;
            stage = 3;
        }

        if ((status == NV_OK) && (hMemory != NV01_NULL_OBJECT))
        {
            NvU64 done = 0;

            mapParams.hDma = hVirtual;
            while ((status == NV_OK) && (done < length))
            {
                mapParams.length = length - done;
                if (piece != 0)
                {
                    mapParams.length = NV_MIN(mapParams.length,
                                              piece - (base + done) % piece);
                }
                mapParams.offset = offset + done;
                /* Not _DMA_OFFSET_FIXED: relative to the virtual allocation. */
                mapParams.dmaOffset = done;
                status = pRmApi->MapWithSecInfo(pRmApi, &mapParams, &secInfo);
                stage = (status != NV_OK) ? 2 : 0;
                if ((status == NV_OK) && (mapParams.dmaOffset != base + done))
                {
                    status = NV_ERR_INVALID_STATE;
                    stage = 3;
                }
                done += mapParams.length;
            }
        }

        if (status != NV_OK)
        {
            portMemSet(&s_mapFailure, 0, sizeof(s_mapFailure));
            s_mapFailure.stage = stage;
            s_mapFailure.status = status;
            s_mapFailure.bSmallPages = bSmallPages;
            s_mapFailure.base = base;
            s_mapFailure.length = length;
            s_mapFailure.offset = offset;
            if (rmapiLockAcquire(RMAPI_LOCK_FLAGS_READ, RM_LOCK_MODULES_OSAPI) == NV_OK)
            {
                _eclipse_rm_frontend_uvm_va_ranges(hClient, hVaSpace, &s_mapFailure);
                rmapiLockRelease();
            }
            s_bMapFailure = NV_TRUE;
        }

        if ((status != NV_OK) && (hVirtual != NV01_NULL_OBJECT))
        {
            pRmApi->FreeWithSecInfo(pRmApi, hClient, hVirtual,
                                    RMAPI_FREE_FLAGS_NONE, &secInfo);
        }
        gpumgrThreadDisableExpandedGpuVisibility();
    }
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);

    if (status == NV_OK)
    {
        *phVirtual = hVirtual;
    }
    return status;
}

/*
 * A semaphore pool's pages, `size` bytes from physical `physBase`, as an
 * NV01_MEMORY_SYSTEM_OS_DESCRIPTOR of `hClient` under `hDevice`, cached by
 * the GPU or not as UVM was asked; its handle goes to `phMemory`, for
 * eclipse_rm_frontend_uvm_map to map. The pages are only accepted while the
 * kernel lends them (osCreateMemFromOsDescriptor, eclipse_rm_mem.c).
 *
 * Only a kernel caller may describe memory by its physical address
 * (osdescConstruct), so this one call is made at kernel privilege, though
 * still in the user's client and through the user's open. The CPU sees the
 * pages write-back, as the kernel maps them to the user.
 */
NV_STATUS eclipse_rm_frontend_uvm_pages(
    void     *pOsInfo,
    NvHandle  hClient,
    NvHandle  hDevice,
    NvU64     physBase,
    NvU64     size,
    NvU32     bGpuCached,
    NvHandle *phMemory)
{
    THREAD_STATE_NODE threadState;
    API_SECURITY_INFO secInfo;
    NV_OS_DESC_MEMORY_ALLOCATION_PARAMS allocParams;
    RM_API *pRmApi = rmapiGetInterface(RMAPI_EXTERNAL);
    NvHandle hMemory = NV01_NULL_OBJECT;
    NV_STATUS status;

    if ((pOsInfo == NULL) || (phMemory == NULL) || (size == 0))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }

    secInfo = _eclipse_rm_frontend_uvm_sec_info(pOsInfo, NV_FALSE);
    secInfo.privLevel = RS_PRIV_LEVEL_KERNEL;

    portMemSet(&allocParams, 0, sizeof(allocParams));
    allocParams.type = NVOS32_TYPE_IMAGE;
    allocParams.attr = DRF_DEF(OS32, _ATTR, _LOCATION, _PCI) |
                       DRF_DEF(OS32, _ATTR, _PHYSICALITY, _CONTIGUOUS) |
                       DRF_DEF(OS32, _ATTR, _COHERENCY, _CACHED);
    allocParams.attr2 = bGpuCached ? DRF_DEF(OS32, _ATTR2, _GPU_CACHEABLE, _YES)
                                   : DRF_DEF(OS32, _ATTR2, _GPU_CACHEABLE, _NO);
    allocParams.descriptor = NV_PTR_TO_NvP64((void *) (NvUPtr) physBase);
    allocParams.limit = size - 1;
    allocParams.descriptorType = NVOS32_DESCRIPTOR_TYPE_OS_PHYS_ADDR;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status == NV_OK)
    {
        status = pRmApi->AllocWithSecInfo(pRmApi, hClient, hDevice, &hMemory,
                                          NV01_MEMORY_SYSTEM_OS_DESCRIPTOR,
                                          NV_PTR_TO_NvP64(&allocParams),
                                          sizeof(allocParams),
                                          RMAPI_ALLOC_FLAGS_NONE, NvP64_NULL,
                                          &secInfo);
        gpumgrThreadDisableExpandedGpuVisibility();
    }
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);

    if (status == NV_OK)
    {
        *phMemory = hMemory;
    }
    return status;
}

/*
 * A range of managed memory (cudaMallocManaged) on one GPU: `size` bytes of
 * the process's own pages from user address `va`, which the kernel pinned
 * and lends for this call (frontend/user_pages.rs), made RM memory of
 * `hClient` under `hDevice` -- an NV01_MEMORY_SYSTEM_OS_DESCRIPTOR of the
 * page array os_lock_user_pages hands out, as RmCreateOsDescriptor makes of
 * a cuMemHostRegister range. Its handle goes to `phMemory`; the memory keeps
 * the pages pinned until the RM destroys it. On Linux UVM writes the GPU's
 * PTEs for these pages itself; here the memory is mapped like any other
 * (eclipse_rm_frontend_uvm_map).
 */
NV_STATUS eclipse_rm_frontend_uvm_user_pages(
    void     *pOsInfo,
    NvHandle  hClient,
    NvHandle  hDevice,
    NvU64     va,
    NvU64     size,
    NvU32     bGpuCached,
    NvHandle *phMemory)
{
    THREAD_STATE_NODE threadState;
    API_SECURITY_INFO secInfo;
    NV_OS_DESC_MEMORY_ALLOCATION_PARAMS allocParams;
    RM_API *pRmApi = rmapiGetInterface(RMAPI_EXTERNAL);
    NvHandle hMemory = NV01_NULL_OBJECT;
    NvU32 lockFlags = DRF_NUM(_LOCK_USER_PAGES, _FLAGS, _WRITE, 1);
    NvU64 pageCount;
    void *pPageArray = NULL;
    NV_STATUS status;

    if ((pOsInfo == NULL) || (phMemory == NULL) || (size == 0) ||
        ((va & ~os_page_mask) != 0) || ((size & ~os_page_mask) != 0))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    pageCount = size / os_page_size;

    status = os_lock_user_pages((void *)(NvUPtr)va, pageCount, &pPageArray, lockFlags);
    if (status != NV_OK)
    {
        return status;
    }

    secInfo = _eclipse_rm_frontend_uvm_sec_info(pOsInfo, NV_FALSE);
    secInfo.privLevel = RS_PRIV_LEVEL_KERNEL;

    portMemSet(&allocParams, 0, sizeof(allocParams));
    allocParams.type = NVOS32_TYPE_IMAGE;
    allocParams.attr = DRF_DEF(OS32, _ATTR, _LOCATION, _PCI) |
                       DRF_DEF(OS32, _ATTR, _PHYSICALITY, _NONCONTIGUOUS) |
                       DRF_DEF(OS32, _ATTR, _COHERENCY, _CACHED);
    allocParams.attr2 = bGpuCached ? DRF_DEF(OS32, _ATTR2, _GPU_CACHEABLE, _YES)
                                   : DRF_DEF(OS32, _ATTR2, _GPU_CACHEABLE, _NO);
    allocParams.descriptor = NV_PTR_TO_NvP64(pPageArray);
    allocParams.limit = size - 1;
    allocParams.descriptorType = NVOS32_DESCRIPTOR_TYPE_OS_PAGE_ARRAY;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status == NV_OK)
    {
        status = pRmApi->AllocWithSecInfo(pRmApi, hClient, hDevice, &hMemory,
                                          NV01_MEMORY_SYSTEM_OS_DESCRIPTOR,
                                          NV_PTR_TO_NvP64(&allocParams),
                                          sizeof(allocParams),
                                          RMAPI_ALLOC_FLAGS_NONE, NvP64_NULL,
                                          &secInfo);
        gpumgrThreadDisableExpandedGpuVisibility();
    }
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);

    if (status != NV_OK)
    {
        /* Unless the memdesc took them (osdescConstruct clears the
         * descriptor then, and its teardown unpins them), unpinned as
         * RmCreateOsDescriptor does. */
        if (allocParams.descriptor != NvP64_NULL)
            os_unlock_user_pages(pageCount, pPageArray, lockFlags);
        return status;
    }
    *phMemory = hMemory;
    return NV_OK;
}

/*
 * What the RM says of peer access between RM GPU instances `gpuInstanceA`
 * and `gpuInstanceB`: the NV0000_P2P_CAPS_STATUS_* of reads, writes and
 * atomics, and the P2P_CONNECTIVITY it would go over. This is the answer
 * NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS gives libcuda's cuDeviceCanAccessPeer
 * and nvGpuOpsGetP2PCaps gives nvidia-uvm when it registers the GPUs, and
 * the one UVM_ENABLE_PEER_ACCESS is checked against.
 */
NV_STATUS eclipse_rm_frontend_uvm_p2p_caps(
    NvU32   gpuInstanceA,
    NvU32   gpuInstanceB,
    NvU8   *pReadStatus,
    NvU8   *pWriteStatus,
    NvU8   *pAtomicsStatus,
    NvU32  *pConnectivity)
{
    THREAD_STATE_NODE threadState;
    P2P_CONNECTIVITY connectivity = P2P_CONNECTIVITY_UNKNOWN;
    NvU8 atomics = NV0000_P2P_CAPS_STATUS_NOT_SUPPORTED;
    NV_STATUS status;

    if ((pReadStatus == NULL) || (pWriteStatus == NULL) || (pAtomicsStatus == NULL) ||
        (pConnectivity == NULL) || (gpuInstanceA == gpuInstanceB) ||
        (gpuInstanceA >= 32) || (gpuInstanceB >= 32))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    *pReadStatus = NV0000_P2P_CAPS_STATUS_NOT_SUPPORTED;
    *pWriteStatus = NV0000_P2P_CAPS_STATUS_NOT_SUPPORTED;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status == NV_OK)
    {
        status = rmapiLockAcquire(RMAPI_LOCK_FLAGS_READ, RM_LOCK_MODULES_P2P);
        if (status == NV_OK)
        {
            NvU32 gpuMask = NVBIT(gpuInstanceA) | NVBIT(gpuInstanceB);

            if ((gpumgrGetGpu(gpuInstanceA) == NULL) || (gpumgrGetGpu(gpuInstanceB) == NULL))
            {
                status = NV_ERR_INVALID_DEVICE;
            }
            else
            {
                status = p2pGetCapsStatus(gpuMask, pWriteStatus, pReadStatus,
                                          (NvBool *)&atomics, &connectivity);
            }
            rmapiLockRelease();
        }
        gpumgrThreadDisableExpandedGpuVisibility();
    }
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);

    *pAtomicsStatus = atomics;
    *pConnectivity = (NvU32)connectivity;
    return status;
}

/* NV_MMU_PTE_KIND_SMSKED_MESSAGE (dev_mmu.h), the same from Turing on. */
#define ECLIPSE_UVM_KIND_SMSKED_MESSAGE 0x0F

/*
 * One GPU's UVM_MAP_DYNAMIC_PARALLELISM_REGION: `length` bytes at GPU
 * virtual address `base` of `hVaSpace` (under `hDevice`, both of `hClient`)
 * made a SKED reflected range, which is one PTE of `length` bytes (4 KiB,
 * 64 KiB or 2 MiB, `base` aligned to it). uvm_map_sked_reflected_range
 * writes that PTE valid, of kind SMSKED_MESSAGE, in the local aperture
 * (make_sked_reflected_pte_turing): what a kernel writes through it is a
 * message to SKED, the unit that launches the grids a kernel launches
 * (dynamic parallelism), and its address is never looked at, as
 * kgrobjSetComputeMmio says of the RM's own SKED mapping. Here it is an RM
 * mapping of as much contiguous video memory, allocated as
 * nvGpuOpsAllocPhysical does, with its kind overridden to SMSKED_MESSAGE:
 * the same PTE, its address one of memory the client owns. The memory's
 * handle goes to `phMemory` and the NV50_MEMORY_VIRTUAL's to `phVirtual`;
 * freeing the virtual object unmaps it, and then the memory can go.
 * Nothing is left behind on failure.
 */
NV_STATUS eclipse_rm_frontend_uvm_sked(
    void     *pOsInfo,
    NvU32     bAdmin,
    NvHandle  hClient,
    NvHandle  hDevice,
    NvHandle  hVaSpace,
    NvU64     base,
    NvU64     length,
    NvHandle *phMemory,
    NvHandle *phVirtual)
{
    THREAD_STATE_NODE threadState;
    API_SECURITY_INFO secInfo;
    NV_MEMORY_ALLOCATION_PARAMS memoryParams;
    NV_MEMORY_ALLOCATION_PARAMS virtualParams;
    NVOS46_PARAMETERS mapParams;
    RM_API *pRmApi = rmapiGetInterface(RMAPI_EXTERNAL);
    NvHandle hMemory = NV01_NULL_OBJECT;
    NvHandle hVirtual = NV01_NULL_OBJECT;
    NvU32 pageAttr;
    NvU32 pageAttr2 = 0;
    NvU32 mapPageSize;
    NV_STATUS status;

    if ((pOsInfo == NULL) || (phMemory == NULL) || (phVirtual == NULL))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }

    switch (length)
    {
        case RM_PAGE_SIZE:
            pageAttr = DRF_DEF(OS32, _ATTR, _PAGE_SIZE, _4KB);
            mapPageSize = DRF_DEF(OS46, _FLAGS, _PAGE_SIZE, _4KB);
            break;
        case RM_PAGE_SIZE_64K:
            pageAttr = DRF_DEF(OS32, _ATTR, _PAGE_SIZE, _BIG);
            mapPageSize = DRF_DEF(OS46, _FLAGS, _PAGE_SIZE, _BIG);
            break;
        case RM_PAGE_SIZE_HUGE:
            pageAttr = DRF_DEF(OS32, _ATTR, _PAGE_SIZE, _HUGE);
            pageAttr2 = DRF_DEF(OS32, _ATTR2, _PAGE_SIZE_HUGE, _2MB);
            mapPageSize = DRF_DEF(OS46, _FLAGS, _PAGE_SIZE, _HUGE);
            break;
        default:
            return NV_ERR_INVALID_ARGUMENT;
    }
    if (!NV_IS_ALIGNED64(base, length))
    {
        return NV_ERR_INVALID_ADDRESS;
    }

    secInfo = _eclipse_rm_frontend_uvm_sec_info(pOsInfo, bAdmin);

    portMemSet(&memoryParams, 0, sizeof(memoryParams));
    memoryParams.owner = hClient;
    memoryParams.type = NVOS32_TYPE_IMAGE;
    memoryParams.attr = DRF_DEF(OS32, _ATTR, _LOCATION, _VIDMEM) |
                        DRF_DEF(OS32, _ATTR, _COHERENCY, _UNCACHED) |
                        DRF_DEF(OS32, _ATTR, _PHYSICALITY, _CONTIGUOUS) |
                        pageAttr;
    memoryParams.attr2 = pageAttr2;
    memoryParams.size = length;

    portMemSet(&virtualParams, 0, sizeof(virtualParams));
    virtualParams.owner = hClient;
    virtualParams.type = NVOS32_TYPE_IMAGE;
    virtualParams.flags = NVOS32_ALLOC_FLAGS_VIRTUAL |
                          NVOS32_ALLOC_FLAGS_FIXED_ADDRESS_ALLOCATE;
    virtualParams.attr = pageAttr;
    virtualParams.attr2 = pageAttr2;
    virtualParams.offset = base;
    virtualParams.size = length;
    virtualParams.hVASpace = hVaSpace;

    portMemSet(&mapParams, 0, sizeof(mapParams));
    mapParams.hClient = hClient;
    mapParams.hDevice = hDevice;
    mapParams.offset = 0;
    mapParams.length = length;
    mapParams.flags = DRF_DEF(OS46, _FLAGS, _ACCESS, _READ_WRITE) |
                      DRF_DEF(OS46, _FLAGS, _PAGE_KIND_OVERRIDE, _YES) |
                      mapPageSize;
    mapParams.kindOverride = ECLIPSE_UVM_KIND_SMSKED_MESSAGE;
    /* Not _DMA_OFFSET_FIXED: relative to the virtual allocation, so its start. */
    mapParams.dmaOffset = 0;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status == NV_OK)
    {
        status = pRmApi->AllocWithSecInfo(pRmApi, hClient, hDevice, &hMemory,
                                          NV01_MEMORY_LOCAL_USER,
                                          NV_PTR_TO_NvP64(&memoryParams),
                                          sizeof(memoryParams),
                                          RMAPI_ALLOC_FLAGS_NONE, NvP64_NULL,
                                          &secInfo);

        if (status == NV_OK)
        {
            status = pRmApi->AllocWithSecInfo(pRmApi, hClient, hDevice, &hVirtual,
                                              NV50_MEMORY_VIRTUAL,
                                              NV_PTR_TO_NvP64(&virtualParams),
                                              sizeof(virtualParams),
                                              RMAPI_ALLOC_FLAGS_NONE, NvP64_NULL,
                                              &secInfo);
            if ((status == NV_OK) && (virtualParams.offset != base))
            {
                status = NV_ERR_INVALID_STATE;
            }
        }

        if (status == NV_OK)
        {
            mapParams.hDma = hVirtual;
            mapParams.hMemory = hMemory;
            status = pRmApi->MapWithSecInfo(pRmApi, &mapParams, &secInfo);
            if ((status == NV_OK) && (mapParams.dmaOffset != base))
            {
                status = NV_ERR_INVALID_STATE;
            }
        }

        if (status != NV_OK)
        {
            if (hVirtual != NV01_NULL_OBJECT)
            {
                pRmApi->FreeWithSecInfo(pRmApi, hClient, hVirtual,
                                        RMAPI_FREE_FLAGS_NONE, &secInfo);
            }
            if (hMemory != NV01_NULL_OBJECT)
            {
                pRmApi->FreeWithSecInfo(pRmApi, hClient, hMemory,
                                        RMAPI_FREE_FLAGS_NONE, &secInfo);
            }
        }
        gpumgrThreadDisableExpandedGpuVisibility();
    }
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);

    if (status == NV_OK)
    {
        *phMemory = hMemory;
        *phVirtual = hVirtual;
    }
    return status;
}

/*
 * `length` bytes of video memory of `hClient` under `hDevice`, for a block of
 * managed memory to move to (eclipse_rm_frontend_uvm_move): contiguous, in
 * 64 KiB pages, which is what a 64 KiB aligned block of a managed range's
 * virtual allocation can map. Its handle goes to `phMemory`. What it holds is
 * whatever was there: the move writes all of it before it maps it.
 */
NV_STATUS eclipse_rm_frontend_uvm_vidmem(
    void     *pOsInfo,
    NvU32     bAdmin,
    NvHandle  hClient,
    NvHandle  hDevice,
    NvU64     length,
    NvHandle *phMemory)
{
    THREAD_STATE_NODE threadState;
    API_SECURITY_INFO secInfo;
    NV_MEMORY_ALLOCATION_PARAMS allocParams;
    RM_API *pRmApi = rmapiGetInterface(RMAPI_EXTERNAL);
    NvHandle hMemory = NV01_NULL_OBJECT;
    NV_STATUS status;

    if ((pOsInfo == NULL) || (phMemory == NULL) || (length == 0) ||
        !NV_IS_ALIGNED64(length, RM_PAGE_SIZE_64K))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }

    secInfo = _eclipse_rm_frontend_uvm_sec_info(pOsInfo, bAdmin);

    portMemSet(&allocParams, 0, sizeof(allocParams));
    allocParams.owner = hClient;
    allocParams.type = NVOS32_TYPE_IMAGE;
    allocParams.attr = DRF_DEF(OS32, _ATTR, _LOCATION, _VIDMEM) |
                       DRF_DEF(OS32, _ATTR, _COHERENCY, _UNCACHED) |
                       DRF_DEF(OS32, _ATTR, _PHYSICALITY, _CONTIGUOUS) |
                       DRF_DEF(OS32, _ATTR, _PAGE_SIZE, _BIG);
    allocParams.size = length;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status == NV_OK)
    {
        status = pRmApi->AllocWithSecInfo(pRmApi, hClient, hDevice, &hMemory,
                                          NV01_MEMORY_LOCAL_USER,
                                          NV_PTR_TO_NvP64(&allocParams),
                                          sizeof(allocParams),
                                          RMAPI_ALLOC_FLAGS_NONE, NvP64_NULL,
                                          &secInfo);
        gpumgrThreadDisableExpandedGpuVisibility();
    }
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);

    if (status == NV_OK)
    {
        *phMemory = hMemory;
    }
    return status;
}

/*
 * Moving a block of managed memory between system and video memory.
 *
 * nvidia-uvm.ko moves a page by making the GPU fault on it: it unmaps the
 * page, copies it, maps the copy, and replays what faulted meanwhile. The
 * GPU's replayable faults are not serviced here, and an access to an unmapped
 * page would end the channel, so nothing may run on the VA space while one of
 * its blocks is between two places. The move stops the VA space's channels
 * the way nvGpuOpsDisableVaSpaceChannels does (nv_gpu_ops.c, for a VA space
 * whose faults cannot be serviced either), copies the block with the RM's own
 * copy engine channel, which is no channel of the client's, rewrites the
 * PTEs, and lets the channels go on where they were.
 */

/* What eclipse_rm_frontend_uvm_move answers in `pOutcome`; a mirror of
 * `Moved` (frontend/uvm.rs). */
#define ECLIPSE_UVM_MOVED_NOTHING 0 /* the block is where it was, both memories are free of it */
#define ECLIPSE_UVM_MOVED         1 /* the block is in the destination */
#define ECLIPSE_UVM_MOVE_BUSY     2 /* where it was; the copy engine may still write the destination */
#define ECLIPSE_UVM_MOVE_LOST     3 /* the block is mapped nowhere */

/* eclipse_rm_init.c: waits for a copy, with no RM lock held. */
extern NV_STATUS eclipse_rm_ce_wait(NvU32 gpuInstance, NvU64 submittedWorkId);

/* One control of `pParams` on GSP-RM, by its handles in the RM's own client. */
static NV_STATUS _eclipse_uvm_disable_channels(
    OBJGPU *pGpu,
    NV2080_CTRL_FIFO_DISABLE_CHANNELS_PARAMS *pParams)
{
    RM_API *pRmApi = GPU_GET_PHYSICAL_RMAPI(pGpu);

    return pRmApi->Control(pRmApi, pGpu->hInternalClient, pGpu->hInternalSubdevice,
                           NV2080_CTRL_CMD_FIFO_DISABLE_CHANNELS,
                           pParams, sizeof(*pParams));
}

/*
 * Every channel of `hClient` on `hVaSpace` stopped and preempted, or let run
 * again, under the API lock and the GPU's. The control takes 64 at a time. A
 * stop that fails lets go again of the ones it had stopped.
 */
static NV_STATUS _eclipse_uvm_run_channels_locked(
    RsClient *pClient,
    Device   *pDevice,
    OBJGPU   *pGpu,
    NvHandle  hVaSpace,
    NvBool    bRun)
{
    NV2080_CTRL_FIFO_DISABLE_CHANNELS_PARAMS *pParams;
    OBJVASPACE *pVAS = NULL;
    RS_ORDERED_ITERATOR it;
    NvBool bMore;
    NV_STATUS status;

    status = vaspaceGetByHandleOrDeviceDefault(pClient, RES_GET_HANDLE(pDevice),
                                               hVaSpace, &pVAS);
    if ((status != NV_OK) || (pVAS == NULL))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    pParams = portMemAllocNonPaged(sizeof(*pParams));
    if (pParams == NULL)
    {
        return NV_ERR_NO_MEMORY;
    }
    portMemSet(pParams, 0, sizeof(*pParams));
    pParams->bDisable = !bRun;

    it = kchannelGetIter(pClient, RES_GET_REF(pDevice));
    do
    {
        bMore = clientRefOrderedIterNext(pClient, &it);
        if (bMore)
        {
            KernelChannel *pKernelChannel =
                dynamicCast(it.pResourceRef->pResource, KernelChannel);

            if ((pKernelChannel != NULL) && (pKernelChannel->pVAS == pVAS))
            {
                pParams->hClientList[pParams->numChannels] = RES_GET_CLIENT_HANDLE(pKernelChannel);
                pParams->hChannelList[pParams->numChannels] = RES_GET_HANDLE(pKernelChannel);
                pParams->numChannels++;
            }
        }
        if ((pParams->numChannels == NV2080_CTRL_FIFO_DISABLE_CHANNELS_MAX_ENTRIES) ||
            (!bMore && (pParams->numChannels != 0)))
        {
            NV_STATUS one = _eclipse_uvm_disable_channels(pGpu, pParams);

            if (status == NV_OK)
            {
                status = one;
            }
            pParams->numChannels = 0;
            /* What can be let run is, whatever else fails. */
            if ((one != NV_OK) && !bRun)
            {
                break;
            }
        }
    } while (bMore);

    portMemFree(pParams);
    if ((status != NV_OK) && !bRun)
    {
        _eclipse_uvm_run_channels_locked(pClient, pDevice, pGpu, hVaSpace, NV_TRUE);
    }
    return status;
}

/* The memory `hMemory` of `pClient`, NULL when it is not one. */
static MEMORY_DESCRIPTOR *_eclipse_uvm_memdesc(RsClient *pClient, NvHandle hMemory)
{
    RsResourceRef *pResourceRef;
    Memory *pMemory;

    if (clientGetResourceRef(pClient, hMemory, &pResourceRef) != NV_OK)
    {
        return NULL;
    }
    pMemory = dynamicCast(pResourceRef->pResource, Memory);
    return (pMemory != NULL) ? pMemory->pMemDesc : NULL;
}

/* What of a move is done under the API lock and the GPU's. */
typedef enum
{
    ECLIPSE_UVM_STOP_AND_COPY, /* the channels stopped, and the copy submitted */
    ECLIPSE_UVM_LET_RUN,       /* the channels let run */
} ECLIPSE_UVM_LOCKED_STEP;

typedef struct
{
    void    *pOsInfo;
    NvHandle hClient;
    NvHandle hDevice;
    NvHandle hVaSpace;
    NvHandle hFrom;
    NvU64    fromOffset;
    NvHandle hTo;
    NvU64    toOffset;
    NvU64    length;
    NvU32    gpuInstance; /* out */
    NvU64    workId;      /* out: the copy, for eclipse_rm_ce_wait */
    NvBool   bStopped;    /* out: the channels are stopped */
    NvBool   bSubmitted;  /* out: the copy engine may be writing `hTo` */
} ECLIPSE_UVM_MOVE;

/*
 * The copy of a move, submitted with the video memory named by its physical
 * address, as nvidia-uvm names it on these GPUs. The caller holds the GPU's
 * lock, which every submission to `pCeUtils` is made under.
 *
 * With one comptag line per page the RM makes its CeUtils read and write video
 * memory through an alias of a compressible kind (memmgrInitCeUtils). A block
 * that held a compressed surface before keeps its comptags, and a read through
 * that alias expands the plain bytes the program has there as if they were
 * compressed: the same words over and over, or a clear colour.
 */
static NV_STATUS _eclipse_uvm_submit_copy_locked(
    MemoryManager          *pMemoryManager,
    CEUTILS_MEMCOPY_PARAMS *pCopy)
{
    OBJCHANNEL *pChannel = pMemoryManager->pCeUtils->pChannel;
    NvBool bAlias = pChannel->bUseVasForCeCopy;
    NV_STATUS status;

    if (!pMemoryManager->bCePhysicalVidmemAccessNotSupported)
    {
        pChannel->bUseVasForCeCopy = NV_FALSE;
    }
    status = ceutilsMemcopy(pMemoryManager->pCeUtils, pCopy);
    pChannel->bUseVasForCeCopy = bAlias;
    return status;
}

static NV_STATUS _eclipse_uvm_move_step_locked(
    ECLIPSE_UVM_MOVE       *pMove,
    RsClient               *pClient,
    Device                 *pDevice,
    OBJGPU                 *pGpu,
    ECLIPSE_UVM_LOCKED_STEP step)
{
    MemoryManager *pMemoryManager = GPU_GET_MEMORY_MANAGER(pGpu);
    CEUTILS_MEMCOPY_PARAMS copy;
    NV_STATUS status;

    if (step == ECLIPSE_UVM_LET_RUN)
    {
        return _eclipse_uvm_run_channels_locked(pClient, pDevice, pGpu,
                                                pMove->hVaSpace, NV_TRUE);
    }

    /* Everything the copy needs, before anything is stopped. */
    portMemSet(&copy, 0, sizeof(copy));
    copy.pSrcMemDesc = _eclipse_uvm_memdesc(pClient, pMove->hFrom);
    copy.pDstMemDesc = _eclipse_uvm_memdesc(pClient, pMove->hTo);
    copy.srcOffset = pMove->fromOffset;
    copy.dstOffset = pMove->toOffset;
    copy.length = pMove->length;
    copy.flags = NV0050_CTRL_MEMCOPY_FLAGS_ASYNC;
    if ((copy.pSrcMemDesc == NULL) || (copy.pDstMemDesc == NULL))
    {
        return NV_ERR_INVALID_OBJECT_HANDLE;
    }
    if ((pMemoryManager == NULL) || (pMemoryManager->pCeUtils == NULL) ||
        (pMemoryManager->pCeUtils->pChannel == NULL))
    {
        return NV_ERR_NOT_SUPPORTED;
    }

    status = _eclipse_uvm_run_channels_locked(pClient, pDevice, pGpu,
                                              pMove->hVaSpace, NV_FALSE);
    if (status != NV_OK)
    {
        return status;
    }
    pMove->bStopped = NV_TRUE;

    /* A copy whose submission fails may be submitted in part. */
    pMove->bSubmitted = NV_TRUE;
    status = _eclipse_uvm_submit_copy_locked(pMemoryManager, &copy);
    pMove->workId = copy.submittedWorkId;
    return status;
}

/* `step` of `pMove` under the locks it needs. */
static NV_STATUS _eclipse_uvm_move_step(ECLIPSE_UVM_MOVE *pMove, ECLIPSE_UVM_LOCKED_STEP step)
{
    THREAD_STATE_NODE threadState;
    CLIENT_ENTRY *pClientEntry;
    RmClient *pRmClient;
    NV_STATUS status;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status == NV_OK)
    {
        status = rmapiLockAcquire(API_LOCK_FLAGS_NONE, RM_LOCK_MODULES_OSAPI);
        if (status == NV_OK)
        {
            status = serverutilAcquireClient(pMove->hClient, LOCK_ACCESS_READ,
                                             &pClientEntry, &pRmClient);
            if (status == NV_OK)
            {
                RsClient *pClient = staticCast(pRmClient, RsClient);
                Device *pDevice = NULL;

                /* Only a client made through the caller's own open. */
                status = (pRmClient->pOSInfo == pMove->pOsInfo)
                             ? deviceGetByHandle(pClient, pMove->hDevice, &pDevice)
                             : NV_ERR_INVALID_CLIENT;
                if (status == NV_OK)
                {
                    OBJGPU *pGpu = GPU_RES_GET_GPU(pDevice);
                    GPU_MASK gpusLockedMask = 0;

                    pMove->gpuInstance = pGpu->gpuInstance;
                    GPU_RES_SET_THREAD_BC_STATE(pDevice);
                    status = rmGpuGroupLockAcquire(pGpu->gpuInstance,
                                                   GPU_LOCK_GRP_SUBDEVICE,
                                                   GPUS_LOCK_FLAGS_NONE,
                                                   RM_LOCK_MODULES_OSAPI,
                                                   &gpusLockedMask);
                    if (status == NV_OK)
                    {
                        status = _eclipse_uvm_move_step_locked(pMove, pClient, pDevice,
                                                               pGpu, step);
                        rmGpuGroupLockRelease(gpusLockedMask, GPUS_LOCK_FLAGS_NONE);
                    }
                }
                serverutilReleaseClient(LOCK_ACCESS_READ, pClientEntry);
            }
            rmapiLockRelease();
        }
        gpumgrThreadDisableExpandedGpuVisibility();
    }
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * The PTEs of `[base, base + length)`, a part of the virtual allocation
 * `hVirtual` whose first byte is `virtualBase`: taken from what is mapped
 * there and given to `hTo`. `*pOutcome` says which of the two is mapped.
 */
static NV_STATUS _eclipse_uvm_remap(
    ECLIPSE_UVM_MOVE  *pMove,
    API_SECURITY_INFO *pSecInfo,
    NvHandle           hVirtual,
    NvU64              virtualBase,
    NvU64              base,
    NvU32             *pOutcome)
{
    THREAD_STATE_NODE threadState;
    RM_API *pRmApi = rmapiGetInterface(RMAPI_EXTERNAL);
    NVOS47_PARAMETERS unmap;
    NV_STATUS status;
    NvBool bUnmapped;
    NvU32 attempt;

    portMemSet(&unmap, 0, sizeof(unmap));
    unmap.hClient = pMove->hClient;
    unmap.hDevice = pMove->hDevice;
    unmap.hDma = hVirtual;
    unmap.hMemory = NV01_NULL_OBJECT;
    unmap.flags = DRF_DEF(OS47, _FLAGS, _DEFER_TLB_INVALIDATION, _FALSE);
    unmap.dmaOffset = base;
    unmap.size = pMove->length;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        return status;
    }

    /*
     * An unmap that fails is one the RM refused before it wrote a PTE: the
     * source is still mapped. Otherwise the destination is mapped, or the
     * source again if it cannot be.
     */
    status = pRmApi->UnmapWithSecInfo(pRmApi, &unmap, pSecInfo);
    bUnmapped = (status == NV_OK);
    for (attempt = 0; bUnmapped && (attempt < 2); attempt++)
    {
        NVOS46_PARAMETERS map;
        NV_STATUS mapStatus;

        portMemSet(&map, 0, sizeof(map));
        map.hClient = pMove->hClient;
        map.hDevice = pMove->hDevice;
        map.hDma = hVirtual;
        map.hMemory = (attempt == 0) ? pMove->hTo : pMove->hFrom;
        map.offset = (attempt == 0) ? pMove->toOffset : pMove->fromOffset;
        map.length = pMove->length;
        /* As eclipse_rm_frontend_uvm_map maps a managed range. */
        map.flags = DRF_DEF(OS46, _FLAGS, _ACCESS, _READ_WRITE) |
                    DRF_DEF(OS46, _FLAGS, _CACHE_SNOOP, _ENABLE) |
                    DRF_DEF(OS46, _FLAGS, _PAGE_SIZE, _DEFAULT);
        /* Relative to the virtual allocation (dmaAllocMap). */
        map.dmaOffset = base - virtualBase;
        mapStatus = pRmApi->MapWithSecInfo(pRmApi, &map, pSecInfo);
        if (mapStatus == NV_OK)
        {
            *pOutcome = (attempt == 0) ? ECLIPSE_UVM_MOVED : ECLIPSE_UVM_MOVED_NOTHING;
            break;
        }
        if (status == NV_OK)
        {
            status = mapStatus;
        }
        *pOutcome = ECLIPSE_UVM_MOVE_LOST;
    }
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * The bytes of `[base, base + length)`, a 64 KiB aligned part of a managed
 * range mapped by eclipse_rm_frontend_uvm_map in `hVirtual` (whose first byte
 * is `virtualBase`), moved from `hFrom` at `fromOffset`, which is what is
 * mapped there, to `hTo` at `toOffset`, which is mapped there from then on.
 * All of them are of `hClient` under `hDevice`; `hVaSpace` is the GPU VA
 * space, whose channels stand still meanwhile. `*pOutcome` says where the
 * bytes are, whatever the status.
 */
NV_STATUS eclipse_rm_frontend_uvm_move(
    void     *pOsInfo,
    NvU32     bAdmin,
    NvHandle  hClient,
    NvHandle  hDevice,
    NvHandle  hVaSpace,
    NvHandle  hVirtual,
    NvU64     virtualBase,
    NvU64     base,
    NvU64     length,
    NvHandle  hFrom,
    NvU64     fromOffset,
    NvHandle  hTo,
    NvU64     toOffset,
    NvU32    *pOutcome)
{
    API_SECURITY_INFO secInfo;
    ECLIPSE_UVM_MOVE move;
    NV_STATUS status;
    NV_STATUS runStatus;

    if (pOutcome == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    *pOutcome = ECLIPSE_UVM_MOVED_NOTHING;
    if ((pOsInfo == NULL) || (length == 0) || (base < virtualBase) ||
        !NV_IS_ALIGNED64(base, RM_PAGE_SIZE_64K) ||
        !NV_IS_ALIGNED64(length, RM_PAGE_SIZE_64K))
    {
        return NV_ERR_INVALID_ARGUMENT;
    }

    secInfo = _eclipse_rm_frontend_uvm_sec_info(pOsInfo, bAdmin);
    portMemSet(&move, 0, sizeof(move));
    move.pOsInfo = pOsInfo;
    move.hClient = hClient;
    move.hDevice = hDevice;
    move.hVaSpace = hVaSpace;
    move.hFrom = hFrom;
    move.fromOffset = fromOffset;
    move.hTo = hTo;
    move.toOffset = toOffset;
    move.length = length;

    status = _eclipse_uvm_move_step(&move, ECLIPSE_UVM_STOP_AND_COPY);
    if (status == NV_OK)
    {
        /* With no RM lock held, as it asks. */
        status = eclipse_rm_ce_wait(move.gpuInstance, move.workId);
    }
    if (status == NV_OK)
    {
        status = _eclipse_uvm_remap(&move, &secInfo, hVirtual, virtualBase, base, pOutcome);
    }
    else if (move.bSubmitted)
    {
        *pOutcome = ECLIPSE_UVM_MOVE_BUSY;
    }

    if (move.bStopped)
    {
        runStatus = _eclipse_uvm_move_step(&move, ECLIPSE_UVM_LET_RUN);
        if (runStatus != NV_OK)
        {
            nv_printf(0, "[eclipse-rm-trace] uvm_move: channels not let run again -> 0x%x\n",
                      runStatus);
            if (status == NV_OK)
            {
                status = runStatus;
            }
        }
    }
    return status;
}

/* RM_FREE of `hObject`, as the user, for an object UVM made above. */
NV_STATUS eclipse_rm_frontend_uvm_free(
    void     *pOsInfo,
    NvU32     bAdmin,
    NvHandle  hClient,
    NvHandle  hObject)
{
    THREAD_STATE_NODE threadState;
    API_SECURITY_INFO secInfo;
    RM_API *pRmApi = rmapiGetInterface(RMAPI_EXTERNAL);
    NV_STATUS status;

    if (pOsInfo == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }

    secInfo = _eclipse_rm_frontend_uvm_sec_info(pOsInfo, bAdmin);

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status == NV_OK)
    {
        status = pRmApi->FreeWithSecInfo(pRmApi, hClient, hObject,
                                         RMAPI_FREE_FLAGS_NONE, &secInfo);
        gpumgrThreadDisableExpandedGpuVisibility();
    }
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    return status;
}

/*
 * Nonstall interrupts, polled.
 *
 * A nonstall interrupt is how the GPU tells the RM that a channel's work got
 * somewhere a client asked to hear about: a NON_STALL_INTERRUPT method in
 * its pushbuffer, or a copy or graphics engine's notification. On Linux it
 * arrives on the GPU's MSI, and rm_isr (unix_intr.c) services it at once:
 * intrServiceNonStall_HAL clears the leaf and walks the engine's
 * notification records, which post the OS events bound to them
 * (osNotifyEvent, then nv_post_event). That is what wakes a CUDA thread
 * sleeping on a CU_EVENT_BLOCKING_SYNC event or a context made with
 * CU_CTX_SCHED_BLOCKING_SYNC: libcuda polls the event's file.
 *
 * This port runs with its interrupt enable at DISABLED (eclipse_rm_state_init)
 * and no ISR, so the nonstall leaves the state load enabled latch with the
 * top level masked and nothing ever services them. This is the servicing
 * half of rm_isr, for nonstall only, called by the kernel side while
 * someone waits on an OS event: the same intrServiceNonStall_HAL, under the
 * API lock and the GPUs lock as RmIsrBottomHalf takes them.
 *
 * `*pServicedMask` gets the GPU instances that had one pending.
 */
/*
 * The GSP's event queue, polled: what kgspService_TU102 does when the GSP
 * raises SWGEN0 and the ISR runs on Linux. GSP-RM posts the events it owns
 * (channel and semaphore notifications among them) to that queue and rings
 * SWGEN0; this RM has no ISR, so before this they were only read when some
 * RPC happened to drain the queue. libcuda's host-staged cuMemcpyPeer
 * between two GPUs waits on such an event and asks for
 * NV2080_CTRL_CMD_MC_SERVICE_INTERRUPTS once a second when nothing comes,
 * so each staged chunk took about a second, or never ended. Called with
 * the API lock and every GPU lock held. NV_TRUE if it read the queue.
 */
static NvBool _eclipse_rm_frontend_service_gsp_events(OBJGPU *pGpu)
{
    KernelGsp *pKernelGsp;
    KernelFalcon *pKernelFalcon;
    NvU32 pending;

    if (!IS_GSP_CLIENT(pGpu))
    {
        return NV_FALSE;
    }
    pKernelGsp = GPU_GET_KERNEL_GSP(pGpu);
    if ((pKernelGsp == NULL) || pKernelGsp->bInLockdown)
    {
        return NV_FALSE;
    }
    pKernelFalcon = staticCast(pKernelGsp, KernelFalcon);
    pending = kflcnGetPendingHostInterrupts(pGpu, pKernelFalcon);
    if (!(pending & DRF_DEF(_PFALCON, _FALCON_IRQSTAT, _SWGEN0, _TRUE)))
    {
        return NV_FALSE;
    }
    /* Edge triggered: clear BEFORE draining, as kgspService_TU102 does. */
    kflcnRegWrite_HAL(pGpu, pKernelFalcon, NV_PFALCON_FALCON_IRQSCLR,
                      DRF_DEF(_PFALCON, _FALCON_IRQSCLR, _SWGEN0, _SET));
    kgspRpcRecvEvents(pGpu, pKernelGsp);
    return NV_TRUE;
}

NV_STATUS eclipse_rm_frontend_service_nonstall(NvU32 *pServicedMask)
{
    THREAD_STATE_NODE threadState;
    NV_STATUS status;
    NvU32 gpuCount = 0, gpuMask = 0, gpuInstance = 0, serviced = 0;
    OBJGPU *pGpu;

    if (pServicedMask == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    *pServicedMask = 0;

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status == NV_OK)
    {
        status = rmapiLockAcquire(RMAPI_LOCK_FLAGS_READ, RM_LOCK_MODULES_ISR);
        if (status == NV_OK)
        {
            status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_ISR);
            if (status == NV_OK)
            {
                (void)gpumgrGetGpuAttachInfo(&gpuCount, &gpuMask);
                while ((pGpu = gpumgrGetNextGpu(gpuMask, &gpuInstance)) != NULL)
                {
                    Intr *pIntr = GPU_GET_INTR(pGpu);
                    MC_ENGINE_BITVECTOR engines;

                    if ((pIntr == NULL) || !FULL_GPU_SANITY_CHECK(pGpu))
                    {
                        continue;
                    }
                    bitVectorClrAll(&engines);
                    (void)intrServiceNonStall_HAL(pGpu, pIntr, &engines, &threadState);
                    if (!bitVectorTestAllCleared(&engines))
                    {
                        serviced |= NVBIT(pGpu->gpuInstance);
                    }
                    if (_eclipse_rm_frontend_service_gsp_events(pGpu))
                    {
                        serviced |= NVBIT(pGpu->gpuInstance);
                    }
                }
                rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
            }
            rmapiLockRelease();
        }
        gpumgrThreadDisableExpandedGpuVisibility();
    }
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);

    *pServicedMask = serviced;
    return status;
}

/*
 * Fence interrupts: the nonstall subtree of the CPU interrupt tree, served
 * the way rm_isr serves it on Linux when the tree is handled lockless
 * (unix_intr.c: intrGetPendingNonStall_HAL / intrServiceNonStall_HAL in the
 * top half, then kbifCheckAndRearmMSI), and the way nouveau's
 * gv100_fence_emit32 + nvkm_inth wake a fence waiter.
 *
 * The driver's direct-submit ring follows every fence's SEM_EXECUTE release
 * with a NON_STALL_INTERRUPT method. The host latches the nonstall leaf of
 * the channel's engine and, with that subtree enabled at the top level,
 * sends the MSI. The ISR (udrv-nvidia's interrupt thread, not this RM: the
 * RM's gate can be held for milliseconds by a GSP RPC) clears the leaf,
 * re-arms the top level and the MSI, and wakes the kernel's fence waiters.
 *
 * The ISR touches registers only, so this hands it where they are: the
 * nonstall top-level mask and the BAR0 offsets of its enables, of every
 * leaf in it and of its enable, and the MSI rearm register. Leaves the ISR
 * cleared are handed back (eclipse_rm_frontend_nonstall_records) for the
 * notification records the RM would have walked, so CUDA's OS events still
 * fire.
 *
 * Only the NONSTALL subtree is enabled: stall interrupts stay polled as
 * before (interrupt enable DISABLED, eclipse_rm_state_init), so nothing the
 * ISR cannot clear can hold the line up.
 */
#include "gpu/bif/kernel_bif.h"
#include "published/turing/tu102/dev_vm.h"     /* NV_VIRTUAL_FUNCTION_PRIV_CPU_INTR_* */
#include "published/turing/tu102/dev_nv_xve.h" /* NV_PCFG */

#define ECLIPSE_FENCE_IRQ_TOPS   2
#define ECLIPSE_FENCE_IRQ_LEAVES 8

typedef struct EclipseFenceIrqLayout
{
    NvU32 status;
    NvU32 topMask[ECLIPSE_FENCE_IRQ_TOPS];
    NvU32 topEnSet[ECLIPSE_FENCE_IRQ_TOPS];
    NvU32 topEnClear[ECLIPSE_FENCE_IRQ_TOPS];
    NvU32 leafCount;
    NvU32 leafIdx[ECLIPSE_FENCE_IRQ_LEAVES];
    NvU32 leafReg[ECLIPSE_FENCE_IRQ_LEAVES];
    NvU32 leafEnSetReg[ECLIPSE_FENCE_IRQ_LEAVES];
    /* BAR0 offset whose write re-arms the MSI (NV_PCFG + NV_XVE_CYA_2,
     * kbifRearmMSI_GM107), 0 when the MSI is re-armed by the top-level
     * toggle alone (MSI-X). */
    NvU32 msiRearmReg;
    /* 1 MSI, 2 MSI-X, 0 neither as the RM reads config space. */
    NvU32 msiKind;
    /* The GSP's nonstall vector, its leaf enable cleared while the fence
     * interrupt is on (NV_U32_MAX: none). */
    NvU32 gspVector;
} EclipseFenceIrqLayout;

/* NV_XVE_CYA_2 (maxwell/gm107/dev_nv_xve.h; Turing's rearm is GM107's). */
#define ECLIPSE_XVE_CYA_2 0x00000704

NV_STATUS eclipse_rm_frontend_fence_irq(NvU32 gpuInstance, NvBool bEnable,
                                        EclipseFenceIrqLayout *pOut)
{
    THREAD_STATE_NODE threadState;
    NV_STATUS status;
    OBJGPU *pGpu;
    Intr *pIntr;
    KernelBif *pKernelBif;
    InterruptTable *pIntrTable;
    InterruptTableIter iter;
    NvU32 gspVector;
    NvU64 mask;
    NvU32 i, j;

    if (pOut == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    portMemSet(pOut, 0, sizeof(*pOut));

    threadStateInit(&threadState, THREAD_STATE_FLAGS_NONE);
    status = gpumgrThreadEnableExpandedGpuVisibility();
    if (status != NV_OK)
    {
        threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
        pOut->status = status;
        return status;
    }
    status = rmapiLockAcquire(RMAPI_LOCK_FLAGS_READ, RM_LOCK_MODULES_ISR);
    if (status != NV_OK)
    {
        goto out_vis;
    }
    status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_ISR);
    if (status != NV_OK)
    {
        goto out_api;
    }

    pGpu = gpumgrGetGpu(gpuInstance);
    pIntr = (pGpu != NULL) ? GPU_GET_INTR(pGpu) : NULL;
    if ((pGpu == NULL) || (pIntr == NULL) || !FULL_GPU_SANITY_CHECK(pGpu))
    {
        status = NV_ERR_INVALID_STATE;
        goto out_gpus;
    }
    if (!pGpu->getProperty(pGpu, PDB_PROP_GPU_ALTERNATE_TREE_ENABLED) ||
        IS_VIRTUAL_WITHOUT_SRIOV(pGpu))
    {
        status = NV_ERR_NOT_SUPPORTED;
        goto out_gpus;
    }

    /*
     * The GSP's own nonstall vector is the one source in this subtree the
     * ISR must not take: its events are read from the falcon's IRQSTAT
     * (_eclipse_rm_frontend_service_gsp_events), not from the leaf, and a
     * leaf that follows a source nobody clears at once would re-latch after
     * every re-arm, an interrupt storm. The channel engines (GR, CE, the
     * video engines) latch their leaf per NON_STALL_INTERRUPT and stay.
     */
    gspVector = NV_INTR_VECTOR_INVALID;
    if (intrGetInterruptTable_HAL(pGpu, pIntr, &pIntrTable) == NV_OK)
    {
        for (iter = vectIterAll(pIntrTable); vectIterNext(&iter);)
        {
            INTR_TABLE_ENTRY *pEntry = iter.pValue;
            if (pEntry->mcEngine == MC_ENGINE_IDX_GSP)
            {
                gspVector = pEntry->intrVectorNonStall;
            }
        }
    }
    pOut->gspVector = (gspVector == NV_INTR_VECTOR_INVALID) ? NV_U32_MAX : gspVector;

    if (!bEnable)
    {
        intrDisableTopNonstall_HAL(pGpu, pIntr, &threadState);
        if (gspVector != NV_INTR_VECTOR_INVALID)
        {
            intrWriteRegLeafEnSet_HAL(pGpu, pIntr,
                                      NV_CTRL_INTR_GPU_VECTOR_TO_LEAF_REG(gspVector),
                                      NVBIT(NV_CTRL_INTR_GPU_VECTOR_TO_LEAF_BIT(gspVector)),
                                      &threadState);
        }
        status = NV_OK;
        goto out_gpus;
    }
    if (gspVector != NV_INTR_VECTOR_INVALID)
    {
        intrWriteRegLeafEnClear_HAL(pGpu, pIntr,
                                    NV_CTRL_INTR_GPU_VECTOR_TO_LEAF_REG(gspVector),
                                    NVBIT(NV_CTRL_INTR_GPU_VECTOR_TO_LEAF_BIT(gspVector)),
                                    &threadState);
    }

    mask = intrGetIntrTopNonStallMask_HAL(pGpu, pIntr);
    if (mask == 0)
    {
        status = NV_ERR_NOT_SUPPORTED;
        goto out_gpus;
    }
    pOut->topMask[0] = NvU64_LO32(mask);
    pOut->topMask[1] = NvU64_HI32(mask);
    for (i = 0; i < ECLIPSE_FENCE_IRQ_TOPS; i++)
    {
        pOut->topEnSet[i] = (NvU32)GPU_GET_VREG_OFFSET(pGpu,
                                NV_VIRTUAL_FUNCTION_PRIV_CPU_INTR_TOP_EN_SET(i));
        pOut->topEnClear[i] = (NvU32)GPU_GET_VREG_OFFSET(pGpu,
                                NV_VIRTUAL_FUNCTION_PRIV_CPU_INTR_TOP_EN_CLEAR(i));
    }
    FOR_EACH_INDEX_IN_MASK(64, i, mask)
    {
        for (j = NV_CTRL_INTR_SUBTREE_TO_LEAF_IDX_START(i);
             j <= NV_CTRL_INTR_SUBTREE_TO_LEAF_IDX_END(i); j++)
        {
            NvU32 n = pOut->leafCount;
            if (n >= ECLIPSE_FENCE_IRQ_LEAVES)
            {
                break;
            }
            pOut->leafIdx[n] = j;
            pOut->leafReg[n] = (NvU32)GPU_GET_VREG_OFFSET(pGpu,
                                   NV_VIRTUAL_FUNCTION_PRIV_CPU_INTR_LEAF(j));
            pOut->leafEnSetReg[n] = (NvU32)GPU_GET_VREG_OFFSET(pGpu,
                                   NV_VIRTUAL_FUNCTION_PRIV_CPU_INTR_LEAF_EN_SET(j));
            pOut->leafCount = n + 1;
        }
    }
    FOR_EACH_INDEX_IN_MASK_END;

    pKernelBif = GPU_GET_KERNEL_BIF(pGpu);
    if (pKernelBif != NULL)
    {
        if (kbifIsMSIXEnabled(pGpu, pKernelBif))
        {
            pOut->msiKind = 2;
        }
        else if (kbifIsMSIEnabled(pGpu, pKernelBif))
        {
            pOut->msiKind = 1;
        }
        if ((pOut->msiKind != 2) &&
            pKernelBif->getProperty(pKernelBif, PDB_PROP_KBIF_USE_CONFIG_SPACE_TO_REARM_MSI))
        {
            pOut->msiRearmReg = DRF_BASE(NV_PCFG) + ECLIPSE_XVE_CYA_2;
        }
    }

    /* What RmInitAdapter's intrRestoreNonStall_HAL(HARDWARE) does, for the
     * nonstall subtree only, then the re-arm rm_isr ends with, in case a
     * leaf latched while the subtree was masked. */
    intrEnableTopNonstall_HAL(pGpu, pIntr, &threadState);
    if (pOut->msiRearmReg != 0)
    {
        osGpuWriteReg032(pGpu, pOut->msiRearmReg, 0);
    }
    status = NV_OK;

out_gpus:
    rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
out_api:
    rmapiLockRelease();
out_vis:
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    pOut->status = status;
    return status;
}

/*
 * The half of _intrServiceNonStallLeaf_TU102 the fence ISR left to the RM:
 * `bits` of leaf `leafIdx` were pending and are already cleared; walk the
 * notification records of every engine whose nonstall vector is one of
 * them, which posts the OS events bound to it. Same locks as
 * eclipse_rm_frontend_service_nonstall.
 */
NV_STATUS eclipse_rm_frontend_nonstall_records(NvU32 gpuInstance, NvU32 leafIdx,
                                               NvU32 bits, NvU32 *pServiced)
{
    THREAD_STATE_NODE threadState;
    NV_STATUS status;
    OBJGPU *pGpu;
    Intr *pIntr;
    InterruptTable *pIntrTable;
    InterruptTableIter iter;
    NvU32 serviced = 0;

    if (pServiced == NULL)
    {
        return NV_ERR_INVALID_ARGUMENT;
    }
    *pServiced = 0;
    if (bits == 0)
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
    status = rmapiLockAcquire(RMAPI_LOCK_FLAGS_READ, RM_LOCK_MODULES_ISR);
    if (status == NV_OK)
    {
        status = rmGpuLocksAcquire(GPUS_LOCK_FLAGS_NONE, RM_LOCK_MODULES_ISR);
        if (status == NV_OK)
        {
            pGpu = gpumgrGetGpu(gpuInstance);
            pIntr = (pGpu != NULL) ? GPU_GET_INTR(pGpu) : NULL;
            if ((pIntr != NULL) && FULL_GPU_SANITY_CHECK(pGpu) &&
                (intrGetInterruptTable_HAL(pGpu, pIntr, &pIntrTable) == NV_OK))
            {
                for (iter = vectIterAll(pIntrTable); vectIterNext(&iter);)
                {
                    INTR_TABLE_ENTRY *pEntry = iter.pValue;
                    NvU32 vector = pEntry->intrVectorNonStall;

                    if ((vector == NV_INTR_VECTOR_INVALID) ||
                        (vector < NV_CTRL_INTR_LEAF_IDX_TO_GPU_VECTOR_START(leafIdx)) ||
                        (vector > NV_CTRL_INTR_LEAF_IDX_TO_GPU_VECTOR_END(leafIdx)) ||
                        !(bits & NVBIT(NV_CTRL_INTR_GPU_VECTOR_TO_LEAF_BIT(vector))))
                    {
                        continue;
                    }
                    (void)intrServiceNotificationRecords(pGpu, pIntr, pEntry->mcEngine,
                                                         &threadState);
                    serviced |= NVBIT(NV_CTRL_INTR_GPU_VECTOR_TO_LEAF_BIT(vector));
                }
            }
            rmGpuLocksRelease(GPUS_LOCK_FLAGS_NONE, NULL);
        }
        rmapiLockRelease();
    }
    gpumgrThreadDisableExpandedGpuVisibility();
    threadStateFree(&threadState, THREAD_STATE_FLAGS_NONE);
    *pServiced = serviced;
    return status;
}

/*
 * The instance of an OBJGPU, for osIsGpuAccessible (os_boundary.rs), which
 * answers from the instances the calling process has open.
 */
NvU32 eclipse_rm_frontend_gpu_instance(void *pGpu)
{
    if (pGpu == NULL)
    {
        return NV_U32_MAX;
    }
    return ((OBJGPU *)pGpu)->gpuInstance;
}

/*
 * sizeof() of the nv-ioctl.h payloads the Rust side lays out by hand (and
 * the offset of the one field it reads from RM_MAP_MEMORY's, the event
 * RM_GET_EVENT_DATA copies out, NUMA_INFO's payload and the offset of its
 * count, RM_ALLOC_MEMORY's payload and the offset of its address, and the
 * size of the mapping record it shares with this file), in
 * the order of `LAYOUT` (frontend.rs). The kernel side compares them
 * with its own `size_of` before serving the first ioctl, so a header that
 * moves under a re-pinned submodule refuses the front end instead of
 * writing the wrong bytes back to a client.
 */
NvU32 eclipse_rm_frontend_layout(NvU32 which)
{
    switch (which)
    {
        case 0: return sizeof(nv_ioctl_xfer_t);
        case 1: return sizeof(nv_ioctl_card_info_t);
        case 2: return sizeof(nv_ioctl_rm_api_version_t);
        case 3: return sizeof(nv_ioctl_sys_params_t);
        case 4: return sizeof(nv_ioctl_register_fd_t);
        case 5: return sizeof(nv_ioctl_wait_open_complete_t);
        case 6: return sizeof(nv_ioctl_status_code_t);
        case 7: return sizeof(nv_ioctl_nvos33_parameters_with_fd);
        case 8: return (NvU32) NV_OFFSETOF(nv_ioctl_nvos33_parameters_with_fd, fd);
        case 9: return sizeof(nv_ioctl_alloc_os_event_t);
        case 10: return sizeof(nv_ioctl_free_os_event_t);
        case 11: return sizeof(NVOS41_PARAMETERS);
        case 12: return sizeof(NvUnixEvent);
        case 13: return sizeof(nv_ioctl_numa_info_t);
        case 14: return (NvU32) NV_OFFSETOF(nv_ioctl_numa_info_t, offline_addresses.numEntries);
        case 15: return sizeof(nv_ioctl_nvos02_parameters_with_fd);
        case 16: return (NvU32) NV_OFFSETOF(nv_ioctl_nvos02_parameters_with_fd, params.pMemory);
        case 17: return sizeof(EclipseRmMmapContext);
        default: return 0;
    }
}
