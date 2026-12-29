//! The `/dev/kvm` ioctls that need the fd table or have to sleep:
//! `KVM_CREATE_VM` installs a VM fd, `KVM_CREATE_VCPU` a vCPU fd, and
//! `KVM_RUN` runs the guest from the async dispatcher, where it can yield to
//! the scheduler on a host interrupt and stop for a signal. Everything else
//! is `linux_object::fs::kvm`.

use super::*;
use linux_object::fs::kvm::{self, ioc, IoEventFdArgs, KvmDev, VcpuFd, VmFd};
use linux_object::fs::EventFd;
use linux_object::signal::Sigset;
use linux_object::thread::ThreadExt;

impl Syscall<'_> {
    /// The eventfd `fd` names, if it is one.
    fn eventfd(&self, fd: i32) -> Option<alloc::sync::Arc<EventFd>> {
        self.linux_process()
            .get_file_like(FileDesc::from(fd))
            .ok()
            .and_then(|f| f.downcast_arc::<EventFd>().ok())
    }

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
                ioc::CREATE_VM => match kvm::create_vm(arg) {
                    Ok(vm) => self.linux_process().add_file(vm).map(|fd| fd.into()),
                    Err(e) => Err(e),
                },
                _ => kvm::kvm_dev_ioctl(cmd, arg),
            });
        }
        if let Ok(vm) = file_like.clone().downcast_arc::<VmFd>() {
            return Some(match cmd {
                ioc::CREATE_VCPU => match vm.create_vcpu(arg) {
                    Ok(v) => self.linux_process().add_file(v).map(|fd| fd.into()),
                    Err(e) => Err(e),
                },
                ioc::CREATE_DEVICE => match vm.create_device(arg) {
                    Ok(None) => Ok(0),
                    Ok(Some(dev)) => match self.linux_process().add_file(dev) {
                        // `kvm_create_device.fd`, after `type`.
                        Ok(fd) => UserOutPtr::<u32>::from(arg + 4)
                            .write(usize::from(fd) as u32)
                            .map(|_| 0)
                            .map_err(Into::into),
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                },
                ioc::SET_USER_MEMORY_REGION => {
                    vm.set_memory_region(&self.zircon_process().vmar(), arg)
                }
                ioc::IRQFD => {
                    // `struct kvm_irqfd { u32 fd; u32 gsi; u32 flags; u32
                    // resamplefd; u8 pad[16]; }`
                    let a: [u32; 4] = match UserInPtr::<[u32; 4]>::from(arg).read() {
                        Ok(a) => a,
                        Err(e) => return Some(Err(e.into())),
                    };
                    let efd = self.eventfd(a[0] as i32);
                    // KVM_IRQFD_FLAG_RESAMPLE.
                    let resample = if a[2] & 2 != 0 {
                        self.eventfd(a[3] as i32)
                    } else {
                        None
                    };
                    vm.irqfd(a[1], a[2], efd, resample)
                }
                ioc::HYPERV_EVENTFD => {
                    // `struct kvm_hyperv_eventfd { u32 conn_id; s32 fd; u32
                    // flags; u32 padding[3]; }`
                    let a: [u32; 3] = match UserInPtr::<[u32; 3]>::from(arg).read() {
                        Ok(a) => a,
                        Err(e) => return Some(Err(e.into())),
                    };
                    let efd = self.eventfd(a[1] as i32);
                    vm.hyperv_eventfd(a[0], a[2], efd)
                }
                ioc::IOEVENTFD => {
                    let a: IoEventFdArgs = match UserInPtr::<IoEventFdArgs>::from(arg).read() {
                        Ok(a) => a,
                        Err(e) => return Some(Err(e.into())),
                    };
                    let efd = self
                        .linux_process()
                        .get_file_like(FileDesc::from(a.fd))
                        .ok()
                        .and_then(|f| f.downcast_arc::<EventFd>().ok());
                    vm.ioeventfd(&a, efd)
                }
                _ => vm.ioctl(request, arg, 0, 0),
            });
        }
        if let Some(vcpu) = file_like.downcast_ref::<VcpuFd>() {
            return Some(match cmd {
                ioc::RUN => match vcpu.run_sigmask() {
                    None => vcpu.run().await,
                    // `KVM_SET_SIGNAL_MASK`: the guest runs with that mask,
                    // and the thread's own comes back after, as in Linux. A
                    // signal that ended the run stays pending (QEMU takes
                    // its kick with `sigtimedwait`).
                    Some(mask) => {
                        let thread = alloc::sync::Arc::clone(self.thread);
                        let old = {
                            let mut lt = thread.lock_linux();
                            let old = lt.signal_mask();
                            lt.set_signal_mask(Sigset::new(mask));
                            old
                        };
                        self.linux_process().pull_shared_pending_into(&thread);
                        let r = vcpu.run().await;
                        thread.lock_linux().set_signal_mask(old);
                        r
                    }
                },
                _ => vcpu.ioctl(request, arg, 0, 0),
            });
        }
        None
    }
}
