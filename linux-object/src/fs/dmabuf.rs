//! dma-buf: a shareable handle to a buffer's physical memory.
//!
//! Used by DRM PRIME (`PRIME_HANDLE_TO_FD` / `PRIME_FD_TO_HANDLE`) to pass GPU
//! buffers between DRM nodes — e.g. a buffer rendered on `/dev/dri/renderD128`
//! (Mesa llvmpipe) exported as a dma-buf fd and imported into `/dev/dri/card0`
//! for scanout. The dma-buf just carries the backing frames (a contiguous
//! `VmObject`) plus its physical address and size; the pixel layout
//! (width/height/format/pitch) travels separately via `ADDFB2`.
//!
//! For nouveau-uAPI GEM objects the dma-buf also holds a `gem_mmap` reference
//! ([`super::devfs::drm::DMABUF_HOLDER`]) for its whole lifetime. Without that,
//! the exporter's `GEM_CLOSE` after `PRIME_HANDLE_TO_FD` (the normal DRI3
//! dance under Xwayland) frees the object while the fd is still in flight to
//! the importer — see the module docs on `DMABUF_HOLDER`.

use super::*;
use alloc::sync::Arc;
use lock::Mutex;
use zircon_object::object::*;
use zircon_object::vm::{page_aligned, roundup_pages};

/// A dma-buf file object.
pub struct DmaBuf {
    base: KObjectBase,
    /// Physical base address of the backing buffer.
    pub phys_addr: u64,
    /// Buffer size in bytes.
    pub size: usize,
    /// Backing frames — kept alive while the dma-buf (or any GEM handle
    /// imported from it) is referenced.
    vmo: Arc<VmObject>,
    /// Nouveau-uAPI GEM handle this dma-buf was exported from, if any. The
    /// corresponding `DMABUF_HOLDER` reference is taken in [`Self::from_prime`]
    /// / [`Self::dup`] and released in [`Drop`]. `None` for dumb/generic
    /// exports, which stay alive via `vmo` alone.
    nouveau_handle: Option<u32>,
    /// What the fd is open as: the access mode and `O_CLOEXEC` the exporter
    /// asked for in `drm_prime_handle.flags` (see [`prime_open_flags`]),
    /// plus whatever `fcntl(F_SETFL)` set since.
    flags: Mutex<OpenFlags>,
}

impl_kobject!(DmaBuf);

/// What a dma-buf fd exported with `flags` (`drm_prime_handle.flags`, the
/// `DRM_CLOEXEC | DRM_RDWR` word) is open as.
///
/// Linux hands the word to `dma_buf_export` and `dma_buf_fd` as if it were an
/// `open(2)` flags word: `dma_buf_getfile` keeps `flags & (O_ACCMODE |
/// O_NONBLOCK)` as the file's mode, so without `DRM_RDWR` (`O_RDWR`) the fd
/// is `O_RDONLY` and a `MAP_SHARED | PROT_WRITE` mapping of it is `EACCES`;
/// and `get_unused_fd_flags(flags)` sets `FD_CLOEXEC` only for
/// `DRM_CLOEXEC` (`O_CLOEXEC`). Here every export used to come back
/// `O_RDWR | O_CLOEXEC` whatever the caller wrote: an exporter that left
/// `DRM_CLOEXEC` out because it meant to hand the fd across an `exec` lost
/// it, and a read-only export could be mapped and written.
pub fn prime_open_flags(flags: u32) -> OpenFlags {
    use super::devfs::drm_scheme::{DRM_CLOEXEC, DRM_RDWR};
    let mut open = if flags & DRM_RDWR != 0 {
        OpenFlags::RDWR
    } else {
        OpenFlags::RDONLY
    };
    if flags & DRM_CLOEXEC != 0 {
        open |= OpenFlags::CLOEXEC;
    }
    open
}

impl DmaBuf {
    /// Wrap a buffer's physical memory in a shareable dma-buf object.
    ///
    /// Prefer [`Self::from_prime`] when the export came from a known GEM
    /// handle: that path takes the nouveau reference a DRI3 importer needs.
    /// The fd is open as a `DRM_CLOEXEC | DRM_RDWR` export would be.
    pub fn new(phys_addr: u64, size: usize, vmo: Arc<VmObject>) -> Arc<Self> {
        Arc::new(Self {
            base: KObjectBase::new(),
            phys_addr,
            size,
            vmo,
            nouveau_handle: None,
            flags: Mutex::new(OpenFlags::RDWR | OpenFlags::CLOEXEC),
        })
    }

    /// Like [`Self::new`], but if `gem_handle` is a nouveau-uAPI object, take a
    /// `DMABUF_HOLDER` reference so the exporter can `GEM_CLOSE` its local
    /// handle without freeing the buffer out from under this fd; and open the
    /// fd as `flags` (the `drm_prime_handle.flags` word) says, see
    /// [`prime_open_flags`].
    pub fn from_prime(
        gem_handle: u32,
        phys_addr: u64,
        size: usize,
        vmo: Arc<VmObject>,
        flags: u32,
    ) -> Arc<Self> {
        let nouveau_handle = if gem_handle >= zcore_drivers::scheme::gem_mmap::DRIVER_HANDLE_BASE {
            super::devfs::drm::dmabuf_take_gem_ref(gem_handle);
            Some(gem_handle)
        } else {
            None
        };
        Arc::new(Self {
            base: KObjectBase::new(),
            phys_addr,
            size,
            vmo,
            nouveau_handle,
            flags: Mutex::new(prime_open_flags(flags)),
        })
    }

    /// The backing frames, for importing into another DRM node's GEM table.
    pub fn vmo(&self) -> Arc<VmObject> {
        self.vmo.clone()
    }

    /// `DMA_BUF_IOCTL_EXPORT_SYNC_FILE`: a `sync_file` that is ready once
    /// everything a **writer** (`write`) or a **reader** of the buffer has
    /// to wait for is done -- `dma_resv_get_singleton` of the buffer's
    /// reservation, as a `dma_fence_array`. That is the GPU work queued by
    /// every process that maps it ([`super::devfs::drm::queued_fences`]:
    /// nouveau's `EXEC` fences are `DMA_RESV_USAGE_WRITE` on every external
    /// object of the VM, so a reader waits for them as much as a writer)
    /// and the fences userspace imported onto it, of the usage the access
    /// has to respect ([`zcore_drivers::scheme::resv::fences`]).
    /// `drm.export_sync_file=imported` leaves the GPU work out
    /// ([`zcore_drivers::scheme::resv::ExportMode`]). A buffer
    /// nobody is touching gives a `sync_file` that is signaled already
    /// (Linux: the stub fence). The fd is close-on-exec, as
    /// `get_unused_fd_flags(O_CLOEXEC)` makes it.
    ///
    /// This is how Xwayland fences its copy of a window it cannot flip
    /// (`xwl_glamor_get_fence`), and how Mesa's WSI, without
    /// `linux-drm-syncobj-v1`, learns when the compositor is done reading a
    /// swapchain image before rendering into it again. The ioctl was
    /// `ENOTTY`, so both went without and read or wrote the buffer whenever
    /// they liked.
    pub fn export_sync_file(&self, write: bool) -> Arc<SyncobjHandle> {
        if let Some(handle) = self.nouveau_handle {
            super::devfs::x11_present::on_sync_file(handle);
        }
        self.access_fence(write)
    }

    /// The fence a CPU or GPU access of the given kind has to wait for:
    /// what [`Self::export_sync_file`] hands out, without the per-frame
    /// trace. Also what `DMA_BUF_IOCTL_SYNC` and `poll` wait on.
    pub fn access_fence(&self, write: bool) -> Arc<SyncobjHandle> {
        use zcore_drivers::scheme::resv::{export_mode, ExportMode};
        // The jobs the DRM core's EXEC queue still holds for the processes
        // whose rings the probes below stand for: on no ring yet, so no
        // probe covers them (`exec_sched::job_fences_of`). Taken FIRST: a
        // job sent meanwhile is in this list (its fence follows the ring
        // once the driver attached it), never in neither.
        let scheduled =
            super::devfs::drm_scheme::exec_sched::job_fences_with(|| match self.nouveau_handle {
                Some(handle) if export_mode() != ExportMode::Imported => {
                    super::devfs::drm::job_pids(handle, export_mode() == ExportMode::Queued)
                }
                _ => alloc::vec::Vec::new(),
            });
        let hw = match self.nouveau_handle {
            Some(handle) if export_mode() != ExportMode::Imported => {
                super::devfs::drm::queued_fences(handle)
            }
            _ => alloc::vec::Vec::new(),
        };
        let mut deps = zcore_drivers::scheme::resv::fences(self.phys_addr, write);
        // A job's fence is a write: readers and writers both wait for it.
        deps.extend(scheduled.deps());
        let carrier = zcore_drivers::scheme::syncobj::bundle_fence(&hw, &deps);
        // `scheduled` lets its references go here: the merge's links keep
        // what they still wait for (the orphan rule).
        drop(scheduled);
        SyncobjHandle::new_sync_file(carrier, 1)
    }

    /// `DMA_BUF_IOCTL_IMPORT_SYNC_FILE`: put the fence of a `sync_file` on
    /// the buffer, as a write into it when `write` (`dma_resv_add_fence`
    /// with `DMA_RESV_USAGE_WRITE`, else `_READ`), for its implicit-sync
    /// consumers to wait for: `GEM_CPU_PREP`, a scanout of it, and the next
    /// [`Self::export_sync_file`]. `fence` has to be a `sync_file`
    /// (`sync_file_get_fence` on a syncobj fd, or any other, finds no fence:
    /// EINVAL), and its syncobj still live.
    pub fn import_sync_file(&self, write: bool, fence: &SyncobjHandle) -> LxResult {
        if let Some(handle) = self.nouveau_handle {
            super::devfs::x11_present::on_sync_file(handle);
        }
        let point = fence.sync_file_point.ok_or(LxError::EINVAL)?;
        if !zcore_drivers::scheme::resv::add_fence(self.phys_addr, fence.handle, point, write) {
            return Err(LxError::EINVAL);
        }
        Ok(())
    }
}

impl DmaBuf {
    /// Whether an access of the given kind could start now: the fence
    /// [`Self::access_fence`] gives has signaled.
    pub fn access_ready(&self, write: bool) -> bool {
        let fence = self.access_fence(write);
        fence.poll(PollEvents::IN).is_ok_and(|s| s.read)
    }

    /// `dma_buf_begin_cpu_access` (`DMA_BUF_IOCTL_SYNC` without
    /// `DMA_BUF_SYNC_END`): sleep until the fences a CPU reader (or, with
    /// `write`, a CPU writer) has to respect have signaled, as
    /// `__dma_buf_begin_cpu_access` does with
    /// `dma_resv_wait_timeout(resv, dma_resv_usage_rw(write), true,
    /// MAX_SCHEDULE_TIMEOUT)`: interruptible, no deadline.
    ///
    /// The ioctl used to answer at once, so a client that brackets its CPU
    /// reads of a GPU-rendered buffer with `SYNC` (Firefox's and Chromium's
    /// dma-buf surfaces, Mesa's software readbacks) read the buffer while
    /// the GPU, or another process's GPU work, was still writing it.
    pub async fn begin_cpu_access(&self, write: bool) -> LxResult {
        loop {
            let fence = self.access_fence(write);
            let status = fence.async_poll(PollEvents::IN).await?;
            if status.read {
                return Ok(());
            }
        }
    }
}

/// `DMA_BUF_IOCTL_SYNC` with valid `flags` that starts a CPU access (no
/// `DMA_BUF_SYNC_END`): whether the access writes. `None` for an end of
/// access, or for flags the ioctl refuses (it answers those itself).
pub fn sync_begins_access(flags: u64) -> Option<bool> {
    if flags & !DMA_BUF_SYNC_VALID_FLAGS_MASK != 0
        || flags & DMA_BUF_SYNC_RW == 0
        || flags & DMA_BUF_SYNC_END != 0
    {
        return None;
    }
    Some(flags & DMA_BUF_SYNC_WRITE != 0)
}

impl Drop for DmaBuf {
    fn drop(&mut self) {
        if let Some(handle) = self.nouveau_handle.take() {
            super::devfs::drm::dmabuf_drop_gem_ref(handle);
        }
    }
}

/// `DMA_BUF_IOCTL_SYNC`: `_IOW('b', 0, struct dma_buf_sync)`, one `__u64` of
/// flags.
pub const DMA_BUF_IOCTL_SYNC: usize = 0x4008_6200;
/// `DMA_BUF_SET_NAME` as the header first spelt it (`_IOW('b', 1, __u32)`)
/// and as it spells it now (`_IOW('b', 1, const char *)`); the kernel takes
/// both.
const DMA_BUF_SET_NAME_A: usize = 0x4004_6201;
const DMA_BUF_SET_NAME_B: usize = 0x4008_6201;
/// `DMA_BUF_SYNC_READ | DMA_BUF_SYNC_WRITE`.
const DMA_BUF_SYNC_RW: u64 = 1 | 2;
/// `DMA_BUF_SYNC_END`.
const DMA_BUF_SYNC_END: u64 = 4;
/// `DMA_BUF_SYNC_VALID_FLAGS_MASK`.
const DMA_BUF_SYNC_VALID_FLAGS_MASK: u64 = DMA_BUF_SYNC_RW | DMA_BUF_SYNC_END;
/// `DMA_BUF_NAME_LEN`.
const DMA_BUF_NAME_LEN: usize = 32;
/// `DMA_BUF_SYNC_WRITE`.
const DMA_BUF_SYNC_WRITE: u64 = 2;
/// `DMA_BUF_IOCTL_EXPORT_SYNC_FILE`: `_IOWR('b', 2, struct
/// dma_buf_export_sync_file)`, a `__u32 flags` in and a `__s32 fd` out.
pub const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: u32 = 0xc008_6202;
/// `DMA_BUF_IOCTL_IMPORT_SYNC_FILE`: `_IOW('b', 3, struct
/// dma_buf_import_sync_file)`, the same two words, both in.
pub const DMA_BUF_IOCTL_IMPORT_SYNC_FILE: u32 = 0x4008_6203;

/// The `flags` of `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` and `IMPORT_SYNC_FILE`,
/// checked first as `dma_buf_export_sync_file` / `dma_buf_import_sync_file`
/// check them: only `DMA_BUF_SYNC_READ` and `DMA_BUF_SYNC_WRITE` (EINVAL for
/// any other bit, `SYNC_END` included), and at least one of them. Says
/// whether the access is a **write**: the usage of the fence an import puts
/// on the buffer, and what an export has to wait for (`dma_resv_usage_rw`:
/// a reader waits for the writes, a writer for everything).
pub fn sync_file_usage(flags: u32) -> LxResult<bool> {
    let flags = u64::from(flags);
    if flags & !DMA_BUF_SYNC_RW != 0 || flags & DMA_BUF_SYNC_RW == 0 {
        return Err(LxError::EINVAL);
    }
    Ok(flags & DMA_BUF_SYNC_WRITE != 0)
}

#[async_trait]
impl FileLike for DmaBuf {
    fn flags(&self) -> OpenFlags {
        *self.flags.lock()
    }

    /// `dma_buf_dname`: `/dmabuf:` and the buffer's name, which nothing
    /// here keeps (`DMA_BUF_SET_NAME` is checked and dropped).
    fn link_name(&self) -> String {
        String::from("/dmabuf:")
    }

    fn set_flags(&self, f: OpenFlags) -> LxResult {
        // Same trap as syncobj/epoll/perf before `take_settable`: a hardcoded
        // `flags()` plus a no-op `set_flags` made `fcntl(F_SETFL, O_NONBLOCK)`
        // "succeed" while `F_GETFL` never changed.
        self.flags.lock().take_settable(f);
        Ok(())
    }

    // `dma_buf_fops` has no read or write: `vfs_read`/`vfs_write` answer
    // EINVAL for a file without them, not ENOSYS.
    async fn read(&self, _buf: &mut [u8]) -> LxResult<usize> {
        Err(LxError::EINVAL)
    }

    fn write(&self, _buf: &[u8]) -> LxResult<usize> {
        Err(LxError::EINVAL)
    }

    async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
        Err(LxError::EINVAL)
    }

    fn write_at(&self, _offset: u64, _buf: &[u8]) -> LxResult<usize> {
        Err(LxError::EINVAL)
    }

    /// Mesa's software dma-buf import (`kms_sw_displaytarget_from_handle`) sizes
    /// the buffer with `lseek(fd, 0, SEEK_END)` before mmap()ing it. Report the
    /// backing size so the import succeeds; without this lseek failed (EBADF on
    /// a non-`File` fd) and eglCreateImageKHR returned EGL_BAD_ALLOC.
    fn seek(&self, pos: SeekFrom) -> LxResult<u64> {
        // `dma_buf_llseek`: "only support discovering the end of the buffer,
        // but also allow SEEK_SET to maintain the idiomatic SEEK_END(0),
        // SEEK_CUR(0) pattern" -- SEEK_END and SEEK_SET, offset 0, and
        // EINVAL for the rest. This took any whence and any offset and
        // answered with arithmetic on a file that has no position, so a
        // client probing the size the Linux way got the right answer and
        // one probing it any other way got a number that meant nothing.
        let (base, offset) = match pos {
            SeekFrom::End(off) => (self.size as u64, off),
            SeekFrom::Start(off) => (0, off as i64),
            SeekFrom::Current(_) => return Err(LxError::EINVAL),
        };
        if offset != 0 {
            return Err(LxError::EINVAL);
        }
        Ok(base)
    }

    /// `dma_buf_ioctl`: `DMA_BUF_IOCTL_SYNC` with its flags validated,
    /// `DMA_BUF_SET_NAME` with its string validated, ENOTTY for the rest.
    /// None of it existed: every ioctl on a dma-buf fd was ENOSYS, and a
    /// client bracketing its CPU access with `SYNC` (Firefox's and
    /// Chromium's dma-buf surfaces do) took that as the fd not being a
    /// dma-buf at all.
    fn ioctl(&self, request: usize, arg1: usize, _arg2: usize, _arg3: usize) -> LxResult<usize> {
        match request {
            DMA_BUF_IOCTL_SYNC => {
                let flags = kernel_hal::user::UserInPtr::<u64>::from(arg1)
                    .read_unaligned()
                    .map_err(|_| LxError::EFAULT)?;
                if flags & !DMA_BUF_SYNC_VALID_FLAGS_MASK != 0 {
                    return Err(LxError::EINVAL);
                }
                // The direction has to be READ, WRITE or both; "neither" is
                // the `default:` arm of the kernel's switch.
                if flags & DMA_BUF_SYNC_RW == 0 {
                    return Err(LxError::EINVAL);
                }
                // `begin_cpu_access`/`end_cpu_access`: the backing here is
                // coherent with the CPU (system memory or a BAR mapping),
                // so there is no cache to flush or invalidate.
                Ok(0)
            }
            DMA_BUF_SET_NAME_A | DMA_BUF_SET_NAME_B => {
                // `strndup_user(buf, DMA_BUF_NAME_LEN)`: the name has to end
                // within 32 bytes (EINVAL otherwise). Nothing here shows it
                // (Linux puts it in fdinfo), so it is checked and dropped.
                let mut name = [0u8; DMA_BUF_NAME_LEN];
                kernel_hal::user::UserInPtr::<u8>::from(arg1)
                    .read_into(&mut name)
                    .map_err(|_| LxError::EFAULT)?;
                if !name.contains(&0) {
                    return Err(LxError::EINVAL);
                }
                Ok(0)
            }
            _ => Err(LxError::ENOTTY),
        }
    }

    /// `dma_buf_poll`: readable (`EPOLLIN`) once the buffer's writes are
    /// done, writable (`EPOLLOUT`) once every fence on it is, the same
    /// fences an export for that access names. Only what `events` asks
    /// about is looked at; the rest reads as not ready, which the caller's
    /// mask drops anyway. It answered ready for both at all times, so a
    /// compositor that polls a client's dma-buf before it samples it
    /// (Mutter, KWin) read buffers the GPU was still writing.
    fn poll(&self, events: PollEvents) -> LxResult<PollStatus> {
        Ok(PollStatus {
            read: events.wants_read() && self.access_ready(false),
            write: events.wants_write() && self.access_ready(true),
            error: false,
            hangup: false,
        })
    }

    async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
        loop {
            let status = self.poll(events)?;
            if (events.wants_read() && status.read)
                || (events.wants_write() && status.write)
                || !(events.wants_read() || events.wants_write())
            {
                return Ok(status);
            }
            // Sleep on the fence of the access that is still held back (a
            // writer's covers a reader's), then look again: a fence put on
            // the buffer meanwhile is in the next one.
            let fence = self.access_fence(!events.wants_read());
            fence.async_poll(PollEvents::IN).await?;
        }
    }

    /// mmap of the dma-buf maps the same backing frames (CPU access for the
    /// software renderer / scanout), from `offset` on and only inside the
    /// buffer; see [`Self::mmap_window`].
    ///
    /// The offset used to be ignored: `mmap(fd, len, offset = 1 page)`
    /// handed back page 0, so a client mapping the second half of an
    /// imported buffer read and wrote its first half.
    fn get_vmo(&self, offset: usize, len: usize) -> LxResult<Arc<VmObject>> {
        self.mmap_window(offset, len)?;
        if offset == 0 {
            return Ok(self.vmo.clone());
        }
        // A slice keeps the frames shared and bakes the offset in, which is
        // what the MAP_PRIVATE path expects (it maps its VMO from 0).
        self.vmo
            .create_slice(offset, roundup_pages(len))
            .map_err(|_| LxError::EINVAL)
    }

    /// `MAP_SHARED`: every mapper gets the one backing VMO, at `offset`.
    /// The default of this method dropped the offset on the floor.
    fn get_vmo_shared(&self, offset: usize, len: usize) -> LxResult<(Arc<VmObject>, usize)> {
        self.mmap_window(offset, len)?;
        Ok((self.vmo.clone(), offset))
    }
}

impl DmaBuf {
    /// `dma_buf_mmap_internal`: the window `[offset, offset + len)` has to lie
    /// inside the buffer, counted in pages (`vm_pgoff + vma_pages(vma) >
    /// dmabuf->size >> PAGE_SHIFT` is `EINVAL`), and `offset` is a page
    /// offset. The buffer's size is rounded UP to pages here, where Linux's
    /// is already page-aligned by the GEM exporter: a dumb buffer's `size` is
    /// `pitch * height`, and its last partial page is backed and mappable.
    ///
    /// Without this a window past the end was silently accepted: `mmap` then
    /// backed the tail with anonymous zero pages, so a client that mapped too
    /// much (or at the wrong offset) wrote into memory no other importer
    /// could see, and never learned it.
    fn mmap_window(&self, offset: usize, len: usize) -> LxResult<()> {
        if !page_aligned(offset) {
            return Err(LxError::EINVAL);
        }
        let end = offset
            .checked_add(roundup_pages(len))
            .ok_or(LxError::EINVAL)?;
        if end > roundup_pages(self.size) {
            return Err(LxError::EINVAL);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `read`/`write` on a dma-buf fd must be `-EINVAL`, not `-ENOSYS`, when
    /// CPU access is not implemented here.
    #[test]
    fn read_write_on_dmabuf_are_einval_not_enosys() {
        use async_std::task::block_on;
        let vmo = VmObject::new_paged(1);
        let fd = DmaBuf::new(0, 4096, vmo);
        let mut buf = [0u8; 8];
        assert_eq!(block_on(fd.read(&mut buf)), Err(LxError::EINVAL));
        assert_eq!(fd.write(&[0u8; 8]), Err(LxError::EINVAL));
        assert_eq!(block_on(fd.read_at(0, &mut buf)), Err(LxError::EINVAL));
    }

    /// `/proc/<pid>/fd` names a dma-buf by `dma_buf_dname`.
    #[test]
    fn a_dmabuf_is_named_as_linux_names_it() {
        let fd = DmaBuf::new(0, 4096, VmObject::new_paged(1));
        assert_eq!(fd.link_name(), "/dmabuf:");
    }

    /// `fcntl(F_SETFL, O_NONBLOCK)` on a dma-buf fd used to return success
    /// while `F_GETFL` stayed forever at the hardcoded RDWR|CLOEXEC.
    #[test]
    fn set_flags_turns_a_blocking_dmabuf_non_blocking() {
        let vmo = VmObject::new_paged(1);
        let fd = DmaBuf::new(0, 4096, vmo);
        assert!(!fd.flags().non_block());
        assert!(fd.flags().close_on_exec());
        let mut f = fd.flags();
        f.set(OpenFlags::NON_BLOCK, true);
        fd.set_flags(f).unwrap();
        assert!(fd.flags().non_block() && fd.flags().close_on_exec());
    }
}

#[cfg(test)]
mod prime_flags_tests {
    //! The exported fd is open as `drm_prime_handle.flags` says, which
    //! `PRIME_HANDLE_TO_FD` never looked at.

    use super::super::devfs::drm_scheme::{DRM_CLOEXEC, DRM_RDWR};
    use super::*;
    use crate::process::LinuxProcess;
    use rcore_fs_ramfs::RamFS;
    use zircon_object::vm::VmObject;

    /// A dumb-buffer export: a handle below the nouveau range touches no
    /// GEM table, so the fd can be built without a DRM node.
    fn exported_with(flags: u32) -> Arc<DmaBuf> {
        DmaBuf::from_prime(1, 0, 4096, VmObject::new_paged(1), flags)
    }

    /// Only `DRM_RDWR` makes the fd writable, only `DRM_CLOEXEC` makes it
    /// close-on-exec, and the two do not bleed into each other.
    #[test]
    fn the_word_maps_to_the_access_mode_and_the_cloexec_bit() {
        // The two bits as libdrm writes them, which is where the word comes
        // from: `DRM_CLOEXEC` IS `O_CLOEXEC` and `DRM_RDWR` IS `O_RDWR`, so
        // the numbers are the ABI and not a naming of our own.
        assert_eq!(DRM_CLOEXEC, 0o2000000);
        assert_eq!(DRM_RDWR, 0o2);
        assert_eq!(prime_open_flags(0), OpenFlags::RDONLY);
        assert_eq!(prime_open_flags(DRM_RDWR), OpenFlags::RDWR);
        assert_eq!(
            prime_open_flags(DRM_CLOEXEC),
            OpenFlags::RDONLY | OpenFlags::CLOEXEC
        );
        assert_eq!(
            prime_open_flags(DRM_CLOEXEC | DRM_RDWR),
            OpenFlags::RDWR | OpenFlags::CLOEXEC
        );
        for flags in [0, DRM_RDWR, DRM_CLOEXEC, DRM_CLOEXEC | DRM_RDWR] {
            assert_eq!(exported_with(flags).flags(), prime_open_flags(flags));
        }
    }

    /// The mode `mmap` checks: an export without `DRM_RDWR` is `O_RDONLY`
    /// (Linux refuses a shared writable mapping of it with `EACCES`), and
    /// one with it is `O_RDWR`. Every export used to be `O_RDWR`.
    #[test]
    fn without_drm_rdwr_the_fd_is_read_only() {
        let ro = exported_with(DRM_CLOEXEC);
        assert!(ro.flags().readable());
        assert!(!ro.flags().writable(), "no DRM_RDWR, no write access");
        let rw = exported_with(DRM_CLOEXEC | DRM_RDWR);
        assert!(rw.flags().readable());
        assert!(rw.flags().writable());
    }

    /// The descriptor `PRIME_HANDLE_TO_FD` installs is close-on-exec exactly
    /// when the word carries `DRM_CLOEXEC`: `add_file` reads the flag off the
    /// object, as it does for `open(O_CLOEXEC)`, so an exporter that meant
    /// to hand the fd across an `exec` keeps it. Every export used to be
    /// close-on-exec.
    #[test]
    fn the_descriptor_is_close_on_exec_only_with_drm_cloexec() {
        let proc = LinuxProcess::new(RamFS::new(), 0);
        let inherited = proc.add_file(exported_with(DRM_RDWR)).unwrap();
        assert!(!proc.fd_cloexec(inherited).unwrap(), "no DRM_CLOEXEC asked");
        let private = proc
            .add_file(exported_with(DRM_CLOEXEC | DRM_RDWR))
            .unwrap();
        assert!(proc.fd_cloexec(private).unwrap());
    }

    /// The generic constructor keeps the `O_RDWR | O_CLOEXEC` every export
    /// used to get.
    #[test]
    fn a_generic_dma_buf_is_read_write_and_close_on_exec() {
        let generic = DmaBuf::new(0, 4096, VmObject::new_paged(1));
        assert_eq!(generic.flags(), OpenFlags::RDWR | OpenFlags::CLOEXEC);
    }
}

#[cfg(test)]
mod fops_tests {
    //! The dma-buf fd's own file operations, against `dma_buf_fops`.

    use super::super::devfs::drm_scheme::DRM_RDWR;
    use super::*;
    use zircon_object::vm::VmObject;

    fn dmabuf() -> Arc<DmaBuf> {
        DmaBuf::from_prime(1, 0, 4096, VmObject::new_paged(1), DRM_RDWR)
    }

    /// `dma_buf_llseek`: SEEK_END(0) is how userspace learns the size, and
    /// SEEK_SET(0) is allowed for the idiom; any other whence or offset is
    /// EINVAL. Any whence and any offset were accepted and answered with
    /// arithmetic on a file that has no position.
    #[test]
    fn lseek_discovers_the_size_and_refuses_everything_else() {
        let d = dmabuf();
        assert_eq!(d.seek(SeekFrom::End(0)), Ok(4096));
        assert_eq!(d.seek(SeekFrom::Start(0)), Ok(0));
        assert_eq!(d.seek(SeekFrom::Current(0)), Err(LxError::EINVAL));
        assert_eq!(d.seek(SeekFrom::End(-8)), Err(LxError::EINVAL));
        assert_eq!(d.seek(SeekFrom::End(8)), Err(LxError::EINVAL));
        assert_eq!(d.seek(SeekFrom::Start(8)), Err(LxError::EINVAL));
        assert_eq!(d.seek(SeekFrom::Current(8)), Err(LxError::EINVAL));
    }

    /// `dma_buf_mmap_internal`: the window has to lie inside the buffer, in
    /// pages, from a page-aligned offset; the exact fit is allowed. A
    /// dumb buffer's `size` is `pitch * height`, so its last partial page
    /// counts as mappable. Every window was accepted.
    #[test]
    fn a_mapping_window_must_lie_inside_the_buffer() {
        const PAGE: usize = 4096;
        let d = DmaBuf::from_prime(1, 0, 3 * PAGE, VmObject::new_paged(3), DRM_RDWR);
        let shared = |offset, len| d.get_vmo_shared(offset, len).map(|(_, off)| off);
        assert_eq!(shared(0, 3 * PAGE), Ok(0), "the whole buffer");
        assert_eq!(
            shared(2 * PAGE, PAGE),
            Ok(2 * PAGE),
            "the last page, exactly"
        );
        assert_eq!(shared(PAGE, 1), Ok(PAGE), "a byte of the second page");
        assert_eq!(
            shared(0, 3 * PAGE + 1),
            Err(LxError::EINVAL),
            "one byte past"
        );
        assert_eq!(
            shared(2 * PAGE, PAGE + 1),
            Err(LxError::EINVAL),
            "past from the end"
        );
        assert_eq!(
            shared(3 * PAGE, PAGE),
            Err(LxError::EINVAL),
            "starting at the end"
        );
        assert_eq!(
            shared(PAGE + 1, PAGE),
            Err(LxError::EINVAL),
            "unaligned offset"
        );
        assert_eq!(
            shared(usize::MAX - PAGE + 1, PAGE),
            Err(LxError::EINVAL),
            "an offset whose window wraps around"
        );
        for (offset, len) in [(0, 3 * PAGE), (2 * PAGE, PAGE), (PAGE, 1)] {
            assert!(
                d.get_vmo(offset, len).is_ok(),
                "private {:#x}+{:#x}",
                offset,
                len
            );
        }
        for (offset, len) in [
            (0, 3 * PAGE + 1),
            (2 * PAGE, PAGE + 1),
            (3 * PAGE, PAGE),
            (PAGE + 1, PAGE),
            (usize::MAX - PAGE + 1, PAGE),
        ] {
            assert_eq!(
                d.get_vmo(offset, len).map(|_| ()),
                Err(LxError::EINVAL),
                "private {:#x}+{:#x}",
                offset,
                len
            );
        }

        // pitch * height that is not a page multiple: the partial page maps.
        let odd = DmaBuf::from_prime(1, 0, PAGE + 1, VmObject::new_paged(2), DRM_RDWR);
        assert_eq!(odd.get_vmo_shared(PAGE, PAGE).map(|(_, off)| off), Ok(PAGE));
        assert_eq!(
            odd.get_vmo_shared(2 * PAGE, PAGE).map(|(_, off)| off),
            Err(LxError::EINVAL)
        );
    }

    /// The offset is honoured: a `MAP_SHARED` window is the one backing VMO
    /// at that offset, and a `MAP_PRIVATE` one is a slice that starts there,
    /// so both see the byte the exporter wrote at `offset`. Both used to hand
    /// back page 0 whatever the offset.
    #[test]
    fn the_mapping_starts_at_the_offset_the_client_asked_for() {
        const PAGE: usize = 4096;
        let backing = VmObject::new_paged(3);
        backing.write(PAGE + 8, b"page one").unwrap();
        let d = DmaBuf::from_prime(1, 0, 3 * PAGE, backing.clone(), DRM_RDWR);

        let (vmo, off) = d.get_vmo_shared(PAGE, PAGE).unwrap();
        assert!(
            Arc::ptr_eq(&vmo, &backing),
            "shared mappers get the one VMO"
        );
        let mut got = [0u8; 8];
        vmo.read(off + 8, &mut got).unwrap();
        assert_eq!(&got, b"page one");

        // The middle page: a slice of the window, not of the rest of the buffer.
        let slice = d.get_vmo(PAGE, PAGE).unwrap();
        assert_eq!(slice.len(), PAGE, "the slice is the window, not the buffer");
        slice.read(8, &mut got).unwrap();
        assert_eq!(&got, b"page one");
        // And it is a view, not a copy: a store through it lands in the buffer.
        slice.write(0, b"via slice").unwrap();
        let mut back = [0u8; 9];
        backing.read(PAGE, &mut back).unwrap();
        assert_eq!(&back, b"via slice");

        assert!(
            Arc::ptr_eq(&d.get_vmo(0, PAGE).unwrap(), &backing),
            "offset 0 is still the buffer itself"
        );
    }

    /// `dma_buf_fops` has no write (nor read): EINVAL, as `vfs_write` answers
    /// for such a file, not ENOSYS.
    #[test]
    fn a_dma_buf_cannot_be_written_through_the_fd() {
        assert_eq!(dmabuf().write(&[0u8; 4]), Err(LxError::EINVAL));
    }

    /// `dma_buf_ioctl`: SYNC takes READ, WRITE or both, with or without END,
    /// and nothing else (EINVAL); SET_NAME wants a string that ends within
    /// 32 bytes (EINVAL); anything else is ENOTTY. Every ioctl was ENOSYS.
    #[test]
    fn sync_and_set_name_are_validated_and_the_rest_is_enotty() {
        let d = dmabuf();
        let sync = |flags: u64| d.ioctl(DMA_BUF_IOCTL_SYNC, &flags as *const u64 as usize, 0, 0);
        for ok in [1u64, 2, 3, 1 | 4, 2 | 4, 3 | 4] {
            assert_eq!(sync(ok), Ok(0), "flags {:#x}", ok);
        }
        assert_eq!(sync(0), Err(LxError::EINVAL), "no direction");
        assert_eq!(sync(4), Err(LxError::EINVAL), "END with no direction");
        assert_eq!(
            sync(8),
            Err(LxError::EINVAL),
            "a flag the kernel does not define"
        );
        assert_eq!(sync(1 << 32), Err(LxError::EINVAL), "in the high word too");
        assert_eq!(
            sync(8 | 1),
            Err(LxError::EINVAL),
            "an undefined flag is refused even next to a direction"
        );
        assert_eq!(
            sync((1 << 32) | 1),
            Err(LxError::EINVAL),
            "and so is one in the high word"
        );

        let name = *b"scanout\0";
        for request in [DMA_BUF_SET_NAME_A, DMA_BUF_SET_NAME_B] {
            assert_eq!(d.ioctl(request, name.as_ptr() as usize, 0, 0), Ok(0));
        }
        let unterminated = [b'x'; DMA_BUF_NAME_LEN];
        assert_eq!(
            d.ioctl(DMA_BUF_SET_NAME_B, unterminated.as_ptr() as usize, 0, 0),
            Err(LxError::EINVAL),
            "a name that does not end within DMA_BUF_NAME_LEN"
        );
        let mut terminated = [b'x'; DMA_BUF_NAME_LEN];
        terminated[DMA_BUF_NAME_LEN - 1] = 0;
        assert_eq!(
            d.ioctl(DMA_BUF_SET_NAME_B, terminated.as_ptr() as usize, 0, 0),
            Ok(0),
            "one that ends on the last byte"
        );

        let flags = 1u64;
        assert_eq!(
            d.ioctl(0x4008_6209, &flags as *const u64 as usize, 0, 0),
            Err(LxError::ENOTTY),
            "an ioctl the dma-buf does not have"
        );
    }
}

#[cfg(test)]
mod sync_file_tests {
    //! `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` / `IMPORT_SYNC_FILE`: the fences a
    //! client puts on a buffer for its implicit-sync users, and the
    //! `sync_file` it reads back before touching the buffer itself. Both
    //! were `ENOTTY`.

    use super::super::devfs::drm_scheme::DRM_RDWR;
    use super::*;
    use zcore_drivers::scheme::{resv, syncobj};
    use zircon_object::vm::VmObject;

    /// A generic (dumb) dma-buf over its own physical range: no driver ring
    /// behind it, so what it carries is exactly what was imported.
    fn dmabuf_at(phys: u64) -> Arc<DmaBuf> {
        DmaBuf::from_prime(1, phys, 4096, VmObject::new_paged(1), DRM_RDWR)
    }

    fn ready(f: &SyncobjHandle) -> bool {
        syncobj::query(f.handle).is_some_and(|p| p >= f.sync_file_point.unwrap())
    }

    /// The flags are read first and as Linux reads them: READ, WRITE or
    /// both, nothing else, and the word says whether the access writes.
    #[test]
    fn the_flags_name_a_read_or_a_write_and_nothing_else() {
        assert_eq!(sync_file_usage(1), Ok(false), "READ");
        assert_eq!(sync_file_usage(2), Ok(true), "WRITE");
        assert_eq!(sync_file_usage(3), Ok(true), "both is a write");
        assert_eq!(sync_file_usage(0), Err(LxError::EINVAL), "no direction");
        assert_eq!(
            sync_file_usage(4),
            Err(LxError::EINVAL),
            "SYNC_END is not a direction"
        );
        assert_eq!(
            sync_file_usage(4 | 1),
            Err(LxError::EINVAL),
            "nor next to one"
        );
        assert_eq!(
            sync_file_usage(8 | 2),
            Err(LxError::EINVAL),
            "an undefined bit"
        );
        assert_eq!(sync_file_usage(1 << 31), Err(LxError::EINVAL));
    }

    /// An import puts the fence on the buffer with the usage its flags
    /// say; an export gives a `sync_file` that waits for what that access
    /// has to wait for: a reader for the writes only, a writer for every
    /// fence; and a buffer nobody fenced exports one that is ready at once.
    #[test]
    fn an_export_waits_for_what_was_imported_by_usage() {
        // The `sync_file` waiter registry this test puts an entry in is
        // process-wide, and the test that asks whether anybody is waiting
        // runs on another thread. See the serial's own comment.
        let _serial = crate::fs::syncobj_eventfd::hardware_fence_tests::TEST_SERIAL.lock();
        let phys = 0x8_0000_0000;
        let d = dmabuf_at(phys);
        let idle = d.export_sync_file(false);
        assert_eq!(
            idle.sync_file_point,
            Some(1),
            "a sync_file, not a syncobj fd"
        );
        assert!(ready(&idle), "nothing to wait for: the stub fence");
        // `get_unused_fd_flags(O_CLOEXEC)` on an anon inode opened with 0.
        assert_eq!(idle.flags(), OpenFlags::RDONLY | OpenFlags::CLOEXEC);

        let reader = syncobj::create(false);
        let writer = syncobj::create(false);
        let read_fence = SyncobjHandle::new_sync_file(reader, 1);
        let write_fence = SyncobjHandle::new_sync_file(writer, 1);
        assert_eq!(d.import_sync_file(false, &read_fence), Ok(()));
        assert_eq!(resv::count(phys), 1);
        let after_read = d.export_sync_file(false);
        assert!(ready(&after_read), "a reader does not wait for a read");
        let writer_after_read = d.export_sync_file(true);
        assert!(!ready(&writer_after_read), "a writer waits for the read");
        assert_eq!(d.import_sync_file(true, &write_fence), Ok(()));
        assert_eq!(resv::count(phys), 2);
        let reader_after_write = d.export_sync_file(false);
        assert!(!ready(&reader_after_write), "a reader waits for the write");
        assert!(syncobj::signal(writer));
        assert!(ready(&reader_after_write));
        assert!(!ready(&writer_after_read), "the read is still in flight");
        assert!(syncobj::signal(reader));
        assert!(ready(&writer_after_read));
        assert_eq!(resv::count(phys), 0, "signaled fences leave the buffer");
        // The imported fence is the one of export time: a reset of its
        // syncobj afterwards does not put it back in flight.
        assert!(syncobj::reset(writer));
        assert!(ready(&d.export_sync_file(true)));
        syncobj::destroy(reader);
        syncobj::destroy(writer);
    }

    /// `sync_file_get_fence`: only a `sync_file` fd carries a fence. A
    /// syncobj fd (`SYNCOBJ_HANDLE_TO_FD` without the flag) is EINVAL and
    /// puts nothing on the buffer, and so is a `sync_file` whose syncobj is
    /// gone. Buffers do not see each other's fences.
    #[test]
    fn only_a_sync_file_can_be_imported_and_buffers_are_apart() {
        // The `sync_file` waiter registry this test puts an entry in is
        // process-wide, and the test that asks whether anybody is waiting
        // runs on another thread. See the serial's own comment.
        let _serial = crate::fs::syncobj_eventfd::hardware_fence_tests::TEST_SERIAL.lock();
        let (a, b) = (0x8_1000_0000, 0x8_2000_0000);
        let da = dmabuf_at(a);
        let db = dmabuf_at(b);
        let s = syncobj::create(false);
        assert!(syncobj::add_ref(s));
        let as_syncobj = SyncobjHandle::new(s);
        assert_eq!(da.import_sync_file(true, &as_syncobj), Err(LxError::EINVAL));
        assert_eq!(resv::count(a), 0);
        let fence = SyncobjHandle::new_sync_file(s, 1);
        assert_eq!(da.import_sync_file(true, &fence), Ok(()));
        assert_eq!(resv::count(a), 1);
        assert_eq!(resv::count(b), 0);
        assert!(
            ready(&db.export_sync_file(true)),
            "the other buffer is free"
        );
        assert!(!ready(&da.export_sync_file(false)));
        // A sync_file whose syncobj went away has no fence to give.
        drop(as_syncobj);
        assert!(syncobj::destroy(s));
        assert_eq!(syncobj::query(s), None);
        assert_eq!(da.import_sync_file(true, &fence), Err(LxError::EINVAL));
        assert_eq!(
            resv::count(a),
            0,
            "and the fence already on the buffer was released with its source"
        );
    }

    /// `DMA_BUF_IOCTL_SYNC` and `poll` respect the buffer's fences as
    /// Linux's `dma_buf_begin_cpu_access` and `dma_buf_poll` do: a CPU
    /// reader waits for the writes, a CPU writer for every fence. Both
    /// answered at once, whatever was still writing the buffer.
    #[test]
    fn a_cpu_access_and_poll_wait_for_the_buffers_fences() {
        let _serial = crate::fs::syncobj_eventfd::hardware_fence_tests::TEST_SERIAL.lock();
        // Only a begin of access with valid flags waits.
        assert_eq!(sync_begins_access(1), Some(false), "READ");
        assert_eq!(sync_begins_access(2), Some(true), "WRITE");
        assert_eq!(sync_begins_access(3), Some(true), "RW");
        assert_eq!(sync_begins_access(1 | 4), None, "an end does not wait");
        assert_eq!(sync_begins_access(0), None, "refused, not waited");
        assert_eq!(sync_begins_access(8 | 1), None, "refused, not waited");

        let phys = 0x8_3000_0000;
        let d = dmabuf_at(phys);
        let both = PollEvents::IN | PollEvents::OUT;
        let idle = d.poll(both).unwrap();
        assert!(idle.read && idle.write, "nothing on it: ready both ways");

        let reader = syncobj::create(false);
        let read_fence = SyncobjHandle::new_sync_file(reader, 1);
        assert_eq!(d.import_sync_file(false, &read_fence), Ok(()));
        let st = d.poll(both).unwrap();
        assert!(st.read, "a read does not hold back a reader");
        assert!(!st.write, "but it holds back a writer");

        let writer = syncobj::create(false);
        let write_fence = SyncobjHandle::new_sync_file(writer, 1);
        assert_eq!(d.import_sync_file(true, &write_fence), Ok(()));
        let st = d.poll(both).unwrap();
        assert!(!st.read && !st.write, "a write holds back everybody");

        // The ioctl sleeps while the write is in flight...
        let early = async_std::task::block_on(async_std::future::timeout(
            core::time::Duration::from_millis(30),
            d.begin_cpu_access(false),
        ));
        assert!(early.is_err(), "a CPU read began under a GPU write");
        // ...and goes on once it has landed; a writer still waits for the
        // read.
        assert!(syncobj::signal(writer));
        let read = async_std::task::block_on(async_std::future::timeout(
            core::time::Duration::from_secs(5),
            d.begin_cpu_access(false),
        ));
        assert_eq!(read.ok(), Some(Ok(())));
        let early_write = async_std::task::block_on(async_std::future::timeout(
            core::time::Duration::from_millis(30),
            d.begin_cpu_access(true),
        ));
        assert!(early_write.is_err(), "a CPU write began under a GPU read");
        assert!(syncobj::signal(reader));
        let write = async_std::task::block_on(async_std::future::timeout(
            core::time::Duration::from_secs(5),
            d.begin_cpu_access(true),
        ));
        assert_eq!(write.ok(), Some(Ok(())));
        let st = d.poll(both).unwrap();
        assert!(st.read && st.write);
        drop(read_fence);
        drop(write_fence);
    }
}
