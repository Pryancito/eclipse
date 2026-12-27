//! The ioctls of `/dev/nvidiactl`, `/dev/nvidia<N>`, `/dev/nvidia-uvm` and
//! `/dev/nvidia-uvm-tools`.
//!
//! They are not dispatched through the inode's `io_control`, which sees
//! neither the fd table nor the caller, and runs under the `File`'s lock:
//! REGISTER_FD names a fd, the RM asks whether the caller has a GPU's node
//! open before it lets a client reach that GPU (`osIsGpuAccessible`), and an
//! effective uid of 0 makes the caller `RS_PRIV_LEVEL_USER_ROOT`. Everything
//! else is `linux_object::fs::devfs::nvidia`, but for the one thing mmap
//! needs to know here: whether the mapping is read-only.
//!
//! The caller's pid and name come from here too, and go all the way into the
//! RM: `client.c` files every client it makes under
//! `osGetCurrentProcess()`, and that pid is the whole of what
//! `NV2080_CTRL_CMD_GPU_GET_PIDS` -- the control NVML asks for
//! `nvidia-smi`'s "Processes" table -- has to answer with.

use super::*;
use linux_object::fs::devfs::nvidia::{caller_name, gpu_mask, pin_user_pages, NvCaller};
use linux_object::fs::devfs::nvidia_uvm::{ToolsOpen, UvmOpen};
use linux_object::fs::devfs::NvidiaOpen;
use linux_object::thread::ThreadExt;

impl Syscall<'_> {
    /// `Some` when `file_like` is an open of an NVIDIA node, with the ioctl's
    /// result; `None` sends the ioctl down the ordinary path. UVM_MM_INITIALIZE
    /// and UVM_REGISTER_GPU_VASPACE name a fd too, and UVM makes RM calls as
    /// the caller, so `/dev/nvidia-uvm` comes through here as well.
    pub(super) fn sys_nvidia_ioctl(
        &self,
        file_like: &Arc<dyn FileLike>,
        request: usize,
        arg: usize,
    ) -> Option<SysResult> {
        self.nvidia_ioctl(file_like, request, arg, None)
    }

    /// `UvmOpen::migrate_ahead`, `None` at once for any other ioctl and file.
    pub(super) fn nvidia_migrate_ahead(
        &self,
        file_like: &Arc<dyn FileLike>,
        request: usize,
        arg: usize,
        done: u64,
    ) -> Option<u64> {
        file_like
            .downcast_ref::<File>()?
            .inode()
            .downcast_ref::<UvmOpen>()?;
        let next = self.nvidia_ioctl(file_like, request, arg, Some(done))?;
        Some(next.ok()? as u64)
    }

    /// The ioctl, or with `ahead` a piece of a migration before it.
    fn nvidia_ioctl(
        &self,
        file_like: &Arc<dyn FileLike>,
        request: usize,
        arg: usize,
        ahead: Option<u64>,
    ) -> Option<SysResult> {
        let inode = file_like.downcast_ref::<File>()?.inode();
        let uvm = inode.downcast_ref::<UvmOpen>();
        let open = inode.downcast_ref::<NvidiaOpen>();
        let tools = inode.downcast_ref::<ToolsOpen>();
        if uvm.is_none() && open.is_none() && tools.is_none() {
            return None;
        }
        let proc = self.linux_process();
        let mask = || {
            gpu_mask(
                proc.get_files()
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|(_, f)| Some(f.downcast_arc::<File>().ok()?.inode())),
            )
        };
        let open_of_fd = |fd: i32| Some(proc.get_file(fd.into()).ok()?.inode());
        let vmar = self.zircon_process().vmar();
        let pin = |va: usize, count: usize, write: bool| pin_user_pages(&vmar, va, count, write);
        let zircon = self.zircon_process();
        // `current->comm` when the process set one (`prctl(PR_SET_NAME)`, or
        // the exec that cut it from the name it ran), and the process's own
        // name otherwise, which is what /proc falls back to.
        let comm = self.thread.lock_linux().comm.clone();
        let name = if comm.is_empty() { zircon.name() } else { comm };
        let caller = NvCaller {
            admin: proc.euid() == 0,
            gpu_mask: &mask,
            open_of_fd: &open_of_fd,
            pin_user_pages: &pin,
            pid: zircon.id() as u32,
            name: caller_name(&name),
        };
        if let Some(tools) = tools {
            return Some(tools.ioctl(request as u32, arg, &caller));
        }
        match (uvm, open) {
            (Some(uvm), _) => {
                if let Some(done) = ahead {
                    let next = uvm.migrate_ahead(request as u32, arg, done, &caller)?;
                    return Some(Ok(next as usize));
                }
                // A CUDA program: its failing calls go to dmesg from now on,
                // and its mmaps are placed top-down, as Linux places them,
                // clear of the low GPU VA the RM keeps: the GPU maps host
                // memory at the CPU's address (`cuMemHostRegister`).
                crate::cuda_failures::note_uvm_caller(self.zircon_process().id());
                vmar.set_mmap_top_down();
                Some(uvm.ioctl(request as u32, arg, &caller))
            }
            (_, Some(open)) => Some(open.ioctl(request as u32, arg, &caller)),
            (None, None) => None,
        }
    }

    /// Whether `file_like` is an open of an NVIDIA node holding a mapping the
    /// RM granted read-only, which mmap installs read-only whatever it was
    /// asked for (see `NvidiaOpen::mmap_read_only`).
    pub(crate) fn nvidia_mmap_read_only(file_like: &Arc<dyn FileLike>) -> bool {
        let Some(file) = file_like.downcast_ref::<File>() else {
            return false;
        };
        let inode = file.inode();
        inode
            .downcast_ref::<NvidiaOpen>()
            .is_some_and(NvidiaOpen::mmap_read_only)
    }
}
