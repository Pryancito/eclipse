//! The commands of `uvm_ioctl` that neither make nor map a range: what
//! a program asks about pageable memory, the discard of managed memory, and
//! what a debugger or a profiler asks of a VA space (`UVM_TOOLS_*`).
//!
//! Where the module has work to do that this port has no counterpart of, the
//! answer is the one the module gives once that work is done, or the one it
//! gives on a machine that cannot do it:
//!
//! - UVM_PAGEABLE_MEM_ACCESS_ON_GPU is false for every GPU, as
//!   UVM_PAGEABLE_MEM_ACCESS is for the VA space: no HMM and no ATS.
//! - UVM_CLEAR_ALL_ACCESS_COUNTERS has nothing to clear: access counters
//!   drive migration, and are never turned on.
//! - UVM_CLEAN_UP_ZOMBIE_RESOURCES frees the managed ranges nothing maps any
//!   more, which every call on a VA space does first
//!   ([`UvmOpen::reap_managed`]).
//! - UVM_DISCARD says the contents of managed memory are no longer wanted,
//!   so that UVM need not copy them when it moves the pages. Here a block
//!   that moves is copied all the same: leaving the contents as they are is
//!   one of the results it allows.
//! - UVM_ALLOC_DEVICE_P2P is NV_ERR_NOT_SUPPORTED, the module's answer for a
//!   GPU whose memory it could not make `struct page`s of
//!   (`device_p2p_initialised`).
//! - UVM_TOOLS_FLUSH_EVENTS waits for the events not yet in a profiler's
//!   queue, and none ever are: a move is over, and told, before the call or
//!   the fault that made it returns (the `events` module).

use super::*;
use core::convert::TryFrom;

/// `UVM_PAGEABLE_MEM_ACCESS_ON_GPU_PARAMS`: `NvProcessorUuid gpu_uuid`,
/// `NvBool pageableMemAccess`, `NV_STATUS rmStatus`.
pub(super) const PAGEABLE_ON_GPU_SIZE: usize = 24;
pub(super) const PAGEABLE_ON_GPU_STATUS: usize = 20;
pub(super) const PAGEABLE_ON_GPU_ACCESS: usize = 16;
/// `UVM_POPULATE_PAGEABLE_PARAMS`: `NvU64 base`, `NvU64 length`, `NvU32
/// flags`, `NV_STATUS rmStatus`.
pub(super) const POPULATE_SIZE: usize = 24;
pub(super) const POPULATE_STATUS: usize = 20;
pub(super) const POPULATE_FLAGS: usize = 16;
/// `UVM_CLEAN_UP_ZOMBIE_RESOURCES_PARAMS`,
/// `UVM_CLEAR_ALL_ACCESS_COUNTERS_PARAMS` and `UVM_TOOLS_FLUSH_EVENTS_PARAMS`:
/// `NV_STATUS rmStatus`.
pub(super) const STATUS_ONLY_SIZE: usize = 4;
/// `UVM_DISCARD_PARAMS`: `NvU64 base`, `NvU64 length`, `NvU64 flags`,
/// `NV_STATUS rmStatus`.
pub(super) const DISCARD_SIZE: usize = 32;
pub(super) const DISCARD_STATUS: usize = 24;
pub(super) const DISCARD_FLAGS: usize = 16;
/// `UVM_DISCARD_FLAGS_UNMAP`, the only flag there is.
const DISCARD_FLAGS_UNMAP: u64 = 1;
/// `UVM_ALLOC_DEVICE_P2P_PARAMS`: `NvU64 base`, `NvU64 length`, `NvU64
/// offset`, `NvProcessorUuid gpuUuid`, `NvS32 rmCtrlFd`, `NvU32 hClient`,
/// `NvU32 hMemory`, `NV_STATUS rmStatus`.
pub(super) const DEVICE_P2P_SIZE: usize = 56;
pub(super) const DEVICE_P2P_STATUS: usize = 52;
pub(super) const DEVICE_P2P_GPU: usize = 24;
/// `UVM_TOOLS_GET_PROCESSOR_UUID_TABLE_PARAMS` and its V2: `NvU64 tablePtr`,
/// `NV_STATUS rmStatus`.
pub(super) const UUID_TABLE_SIZE: usize = 16;
pub(super) const UUID_TABLE_STATUS: usize = 8;
/// `UVM_TOOLS_READ_PROCESS_MEMORY_PARAMS` and its WRITE twin: `NvU64
/// buffer`, `NvU64 size`, `NvU64 targetVa`, `NvU64 bytesRead` (or
/// `bytesWritten`), `NV_STATUS rmStatus`.
pub(super) const PROCESS_MEMORY_SIZE: usize = 40;
pub(super) const PROCESS_MEMORY_STATUS: usize = 32;
pub(super) const PROCESS_MEMORY_DONE: usize = 24;

/// The processors in the first version of the UUID table
/// (`UVM_MAX_PROCESSORS_V1`: the CPU and 32 GPUs) and in the second
/// (`UVM_ID_MAX_PROCESSORS`: the CPU and 8 MIG instances of each of 32).
pub(super) const PROCESSORS_V1: usize = 33;
pub(super) const PROCESSORS_V2: usize = 257;
/// `UVM_PARENT_ID_MAX_SUB_PROCESSORS`: the ids of one GPU in the second.
pub(super) const IDS_PER_GPU: usize = 8;

/// How many pages UVM_POPULATE_PAGEABLE pins at a time, so that the list of
/// them stays small whatever the length asked for.
const POPULATE_BATCH: u64 = 512;

impl UvmOpen {
    /// `uvm_api_pageable_mem_access_on_gpu`: a GPU registered here.
    pub(super) fn pageable_mem_access_on_gpu(&self, params: &mut [u8]) -> u32 {
        if !self.va_space.lock().gpus.contains(&uuid_at(params, 0)) {
            return NV_ERR_INVALID_DEVICE;
        }
        params[PAGEABLE_ON_GPU_ACCESS] = 0;
        NV_OK
    }

    /// `uvm_api_populate_pageable`: every page of the caller's ordinary
    /// memory in the range made, as if it had been touched (for writing where
    /// the memory is writable). Every flag there is is the module's own or its
    /// tests', and is refused. Memory of this file is not pageable memory.
    pub(super) fn populate_pageable(&self, params: &[u8], caller: &NvCaller) -> u32 {
        if u32_at(params, POPULATE_FLAGS) != 0 {
            return NV_ERR_INVALID_ARGUMENT;
        }
        let base = u64_at(params, 0);
        let Some(end) = range_end(base, u64_at(params, 8)) else {
            return NV_ERR_INVALID_ADDRESS;
        };
        {
            // Only managed memory and pools have a CPU mapping: an external
            // range is of the GPU's addresses alone.
            let va_space = self.va_space.lock();
            let managed = va_space.managed.range(..end).next_back();
            let pool = va_space.pools.range(..end).next_back();
            if managed.is_some_and(|(_, range)| range.end > base)
                || pool.is_some_and(|(_, pool)| pool.end > base)
            {
                return NV_ERR_INVALID_ADDRESS;
            }
        }
        let mut at = base;
        while at < end {
            let pages = ((end - at) / PAGE_4K).min(POPULATE_BATCH);
            let status = populate(at, pages, caller);
            if status != NV_OK {
                return status;
            }
            at += pages * PAGE_4K;
        }
        NV_OK
    }

    /// `uvm_api_discard`: managed memory only.
    pub(super) fn discard(&self, params: &[u8]) -> u32 {
        let flags = u64_at(params, DISCARD_FLAGS);
        if flags != 0 && flags != DISCARD_FLAGS_UNMAP {
            return NV_ERR_INVALID_ARGUMENT;
        }
        self.va_space
            .lock()
            .managed_in(u64_at(params, 0), u64_at(params, 8))
            .map_or_else(|status| status, |_| NV_OK)
    }

    /// `uvm_api_alloc_device_p2p`, on a GPU without it.
    pub(super) fn alloc_device_p2p(&self, params: &[u8]) -> u32 {
        let first = u64_at(params, 0).wrapping_add(u64_at(params, 16));
        if range_end(first, u64_at(params, 8)).is_none() {
            return NV_ERR_INVALID_ARGUMENT;
        }
        if !self
            .va_space
            .lock()
            .gpus
            .contains(&uuid_at(params, DEVICE_P2P_GPU))
        {
            return NV_ERR_INVALID_DEVICE;
        }
        NV_ERR_NOT_SUPPORTED
    }

    /// `uvm_tools_get_processor_uuid_table_common`: `processors` UUIDs
    /// written at `tablePtr`, each at its processor's id: the CPU's at 0, and
    /// each GPU registered here after it, by RM instance. The rest are zeros.
    pub(super) fn processor_uuid_table(&self, params: &[u8], processors: usize) -> u32 {
        let ids_per_gpu = if processors == PROCESSORS_V1 {
            1
        } else {
            IDS_PER_GPU
        };
        // The CPU's UUID is all zeros, as the entries of no processor.
        let mut table = alloc::vec![0u8; processors * nvctl::GPU_UUID_LEN];
        let known = self.rm.gpus();
        {
            let va_space = self.va_space.lock();
            for (uuid, instance) in known {
                let at = (1 + instance as usize * ids_per_gpu) * nvctl::GPU_UUID_LEN;
                if !va_space.gpus.contains(&uuid) {
                    continue;
                }
                if let Some(entry) = table.get_mut(at..at + nvctl::GPU_UUID_LEN) {
                    entry.copy_from_slice(&uuid);
                }
            }
        }
        match UserOutPtr::<u8>::from(u64_at(params, 0) as usize).write_array(&table) {
            Ok(()) => NV_OK,
            Err(_) => NV_ERR_INVALID_ADDRESS,
        }
    }

    /// `tools_access_process_memory`: `size` bytes of managed memory from
    /// `targetVa` copied to the caller's `buffer`, or from it when `write`, a
    /// page at a time. How much was copied goes back even when a later page
    /// fails.
    pub(super) fn process_memory(&self, params: &mut [u8], write: bool) -> u32 {
        let buffer = u64_at(params, 0);
        let size = u64_at(params, 8);
        let target = u64_at(params, 16);
        let mut done = 0;
        let mut status = NV_OK;
        while done < size {
            match self.process_memory_page(buffer, target, done, size - done, write) {
                Ok(copied) => done += copied,
                Err(refused) => {
                    status = refused;
                    break;
                }
            }
        }
        params[PROCESS_MEMORY_DONE..][..8].copy_from_slice(&done.to_le_bytes());
        status
    }

    /// The bytes from `done` of [`UvmOpen::process_memory`], at most `left`
    /// and up to the end of their page: how many were copied.
    fn process_memory_page(
        &self,
        buffer: u64,
        target: u64,
        done: u64,
        left: u64,
        write: bool,
    ) -> core::result::Result<u64, u32> {
        let from = target.checked_add(done).ok_or(NV_ERR_INVALID_ADDRESS)?;
        let user = buffer
            .checked_add(done)
            .and_then(|at| usize::try_from(at).ok())
            .ok_or(NV_ERR_INVALID_ARGUMENT)?;
        let now = left.min(PAGE_4K - from % PAGE_4K);
        // The pages are held, not the VA space, across the copy to or from
        // the caller, which may fault.
        let (memory, offset) = self
            .va_space
            .lock()
            .managed_memory_at(from)
            .ok_or(NV_ERR_INVALID_ADDRESS)?;
        if write {
            let bytes = UserInPtr::<u8>::from(user)
                .read_array(now as usize)
                .map_err(|_| NV_ERR_INVALID_ARGUMENT)?;
            memory
                .write(offset, &bytes)
                .map_err(|_| NV_ERR_INVALID_ADDRESS)?;
        } else {
            let mut bytes = alloc::vec![0u8; now as usize];
            memory
                .read(offset, &mut bytes)
                .map_err(|_| NV_ERR_INVALID_ADDRESS)?;
            UserOutPtr::<u8>::from(user)
                .write_array(&bytes)
                .map_err(|_| NV_ERR_INVALID_ARGUMENT)?;
        }
        Ok(now)
    }
}

/// `pages` pages of the caller's from `at` made, by pinning them and letting
/// go: for writing, or for reading where the memory is not writable.
fn populate(at: u64, pages: u64, caller: &NvCaller) -> u32 {
    let pin = |at: u64, pages: u64| {
        let (va, count) = (at as usize, pages as usize);
        match (caller.pin_user_pages)(va, count, true) {
            Err(LxError::EFAULT) => (caller.pin_user_pages)(va, count, false),
            pinned => pinned,
        }
        .map(drop)
    };
    // One that is part writable and part not takes neither whole.
    let made = pin(at, pages).or_else(|refused| match refused {
        LxError::EFAULT => (0..pages).try_for_each(|i| pin(at + i * PAGE_4K, 1)),
        refused => Err(refused),
    });
    match made {
        Ok(()) => NV_OK,
        Err(LxError::ENOMEM) => NV_ERR_NO_MEMORY,
        Err(_) => NV_ERR_INVALID_ADDRESS,
    }
}
