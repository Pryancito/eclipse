//! The `/dev/kvm` ioctls that need the fd table or have to sleep:
//! `KVM_CREATE_VM` installs a VM fd, `KVM_CREATE_VCPU` a vCPU fd, and
//! `KVM_RUN` runs the guest from the async dispatcher, where it can yield to
//! the scheduler on a host interrupt and stop for a signal. Everything else
//! is `linux_object::fs::kvm`.

use super::*;
use linux_object::fs::kvm::{self, ioc, KvmDev, VcpuFd, VmFd};

impl Syscall<'_> {
    /// `Some` when `file_like` is `/dev/kvm`, a VM or a vCPU, with the
    /// ioctl's result; `None` sends the ioctl down the ordinary path.
    pub(super) async fn sys_kvm_ioctl(
        &self,
        file_like: &Arc<dyn FileLike>,
        request: usize,
        arg: usize,
    ) -> Option<SysResult> {
        let cmd = request as u32;
        if let Some(file) = file_like.downcast_ref::<File>() {
            file.inode().downcast_ref::<KvmDev>()?;
            return Some(match cmd {
                ioc::CREATE_VM => {
                    // Machine type 0 only.
                    if arg != 0 {
                        return Some(Err(LxError::EINVAL));
                    }
                    match VmFd::new() {
                        Ok(vm) => self.linux_process().add_file(vm).map(|fd| fd.into()),
                        Err(e) => Err(e),
                    }
                }
                _ => kvm::kvm_dev_ioctl(cmd, arg),
            });
        }
        if let Ok(vm) = file_like.clone().downcast_arc::<VmFd>() {
            return Some(match cmd {
                ioc::CREATE_VCPU => match vm.create_vcpu(arg) {
                    Ok(v) => self.linux_process().add_file(v).map(|fd| fd.into()),
                    Err(e) => Err(e),
                },
                ioc::SET_USER_MEMORY_REGION => {
                    vm.set_memory_region(&self.zircon_process().vmar(), arg)
                }
                _ => vm.ioctl(request, arg, 0, 0),
            });
        }
        if let Some(vcpu) = file_like.downcast_ref::<VcpuFd>() {
            return Some(match cmd {
                ioc::RUN => vcpu.run().await,
                _ => vcpu.ioctl(request, arg, 0, 0),
            });
        }
        None
    }
}
