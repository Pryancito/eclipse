//! Zircon syscall implementations

#![no_std]
#![deny(warnings, unsafe_code, unreachable_patterns)]
#![allow(unexpected_cfgs)]

#[macro_use]
extern crate alloc;

#[macro_use]
extern crate log;

use alloc::sync::Arc;
use core::convert::TryFrom;
use core::sync::atomic::{AtomicI32, Ordering};

use futures::pin_mut;
use kernel_hal::user::{IoVecIn, IoVecOut, UserInOutPtr, UserInPtr, UserOutPtr};
use zircon_object::object::{queue_account, Handle, HandleValue, INVALID_HANDLE};
use zircon_object::object::{wait_signal_many, Clock, KernelObject, KoID, Rights, Signal};
use zircon_object::task::{CurrentThread, ExceptionType, ThreadFn};
use zircon_object::{ZxError, ZxResult};

use self::consts::SyscallType as Sys;
use self::time::Deadline;
use self::user_memory::{check_out, install_handle, install_handle_pair, install_handle_value};

mod channel;
mod consts;
mod counter;
mod cprng;
mod ddk;
mod debug;
mod debuglog;
mod exception;
mod fifo;
mod futex;
mod handle;
#[cfg(feature = "hypervisor")]
mod hypervisor;
mod object;
mod pci;
mod port;
mod resource;
mod signal;
mod socket;
mod stream;
mod syscall_test;
mod system;
mod task;
mod time;
mod user_memory;
mod vmar;
mod vmo;

/// `ZX_EXCP_POLICY_CODE_BAD_SYSCALL`: the `synth_data` is the number.
const POLICY_CODE_BAD_SYSCALL: u32 = 18;

pub struct Syscall<'a> {
    pub thread: &'a CurrentThread,
    pub thread_fn: ThreadFn,
}

impl Syscall<'_> {
    /// Raise `ZX_EXCP_POLICY_ERROR` with `ZX_EXCP_POLICY_CODE_BAD_SYSCALL`
    /// on the current thread, for a syscall that did not come from the vDSO
    /// or has no number the kernel knows. The thread blocks until a handler
    /// resolves the exception, or dies with its process if nobody does.
    pub async fn bad_syscall(&self, num: u32) {
        self.thread
            .raise_synth_exception(ExceptionType::PolicyError, POLICY_CODE_BAD_SYSCALL, num)
            .await;
    }

    pub async fn syscall(&mut self, num: u32, args: [usize; 8]) -> isize {
        // Only the log lines below want the names, and each is a lock and a
        // copy of a string: two allocations on every call for a kernel that
        // logs none of this.
        let (thread_name, proc_name) = if log::log_enabled!(log::Level::Info) {
            (self.thread.name(), self.thread.proc().name())
        } else {
            Default::default()
        };
        let sys_type = match Sys::try_from(num) {
            Ok(t) => t,
            Err(_) => {
                // A number the vDSO would never issue: a policy violation,
                // reported as Zircon reports it (`Threads.BadSyscallNumber`
                // waits for exactly this exception), and refused only once
                // the handler has let the thread go on.
                error!("invalid syscall number: {}", num);
                self.bad_syscall(num).await;
                return ZxError::INVALID_ARGS as _;
            }
        };
        debug!(
            "{}|{} {:?} => args={:x?}",
            proc_name, thread_name, sys_type, args
        );
        match sys_type {
            Sys::CLOCK_GET_BOOT_VIA_KERNEL
            | Sys::CLOCK_GET_MONOTONIC_VIA_KERNEL
            | Sys::TICKS_GET_BOOT_VIA_KERNEL
            | Sys::TICKS_GET_VIA_KERNEL => {
                return kernel_hal::timer::timer_now().as_nanos() as isize;
            }
            _ => {}
        }
        let [a0, a1, a2, a3, a4, a5, a6, a7] = args;
        // The one syscall whose answer is a COUNT rather than a status: it is
        // dispatched apart because the `ZxResult` every other arm returns has
        // nowhere to carry it. Losing this early return costs a
        // `ZX_ERR_NOT_SUPPORTED` from the fallback arm below, which is what the
        // previous shape (a length transmuted into a `ZxError`) traded for
        // undefined behaviour.
        // The test-only syscalls that answer with a NUMBER: a sum, which can
        // be negative (the wrapper's errors) and can be wider than the
        // positive half of a status word (the widening ones). `syscall_status`
        // would turn both into a lie, so they bypass it the way
        // `zx_debuglog_read` does -- except that these return the register
        // raw, with no sign convention of their own to apply.
        if let Some(ret) = self.syscall_test_value(&sys_type, &args) {
            info!("{}|{} {:?} <= {}", proc_name, thread_name, sys_type, ret);
            return ret;
        }
        // Another answer that is not a status: the caller of
        // `zx_syscall_test_handle_create` picks the word that comes back.
        if sys_type == Sys::SYSCALL_TEST_HANDLE_CREATE {
            let ret = self
                .sys_syscall_test_handle_create(a0 as _, a1.into())
                .await;
            info!("{}|{} {:?} <= {}", proc_name, thread_name, sys_type, ret);
            return ret;
        }
        if sys_type == Sys::DEBUGLOG_READ {
            let ret = self.sys_debuglog_read(a0 as _, a1 as _, a2.into(), a3 as _);
            info!("{}|{} {:?} <= {:?}", proc_name, thread_name, sys_type, ret);
            return syscall_status(ret);
        }
        let ret = match sys_type {
            Sys::COUNTER_ADD => self.sys_counter_add(a0 as _, a1 as i64),
            Sys::COUNTER_CREATE => self.sys_counter_create(a0 as _, a1.into()),
            Sys::COUNTER_READ => self.sys_counter_read(a0 as _, a1.into()),
            Sys::COUNTER_WRITE => self.sys_counter_write(a0 as _, a1 as i64),
            Sys::HANDLE_CLOSE => self.sys_handle_close(a0 as _),
            Sys::HANDLE_CLOSE_MANY => self.sys_handle_close_many(a0.into(), a1 as _),
            Sys::HANDLE_DUPLICATE => self.sys_handle_duplicate(a0 as _, a1 as _, a2.into()),
            Sys::HANDLE_REPLACE => self.sys_handle_replace(a0 as _, a1 as _, a2.into()),
            Sys::OBJECT_GET_INFO => {
                self.sys_object_get_info(a0 as _, a1 as _, a2 as _, a3 as _, a4.into(), a5.into())
            }
            Sys::OBJECT_GET_PROPERTY => {
                self.sys_object_get_property(a0 as _, a1 as _, a2 as _, a3 as _)
            }
            Sys::OBJECT_SET_PROPERTY => {
                self.sys_object_set_property(a0 as _, a1 as _, a2 as _, a3 as _)
            }
            Sys::SYSCALL_TEST_RUST_HANDLE => self.sys_syscall_test_rust_handle(a0 as _, a1.into()),
            Sys::SYSCALL_TEST_RUST_INPTR => self.sys_syscall_test_rust_inptr(a0.into(), a1.into()),
            Sys::SYSCALL_TEST_RUST_INOUTPTR => self.sys_syscall_test_rust_inoutptr(a0.into()),
            Sys::SYSCALL_TEST_RUST_OUTPTR => self.sys_syscall_test_rust_outptr(a0 as _, a1.into()),
            Sys::OBJECT_SIGNAL => self.sys_object_signal(a0 as _, a1 as _, a2 as _),
            Sys::OBJECT_SIGNAL_PEER => self.sys_object_signal_peer(a0 as _, a1 as _, a2 as _),
            Sys::OBJECT_WAIT_ONE => {
                self.sys_object_wait_one(a0 as _, a1 as _, a2.into(), a3.into())
                    .await
            }
            Sys::OBJECT_WAIT_MANY => {
                self.sys_object_wait_many(a0.into(), a1 as _, a2.into())
                    .await
            }
            Sys::OBJECT_WAIT_ASYNC => {
                self.sys_object_wait_async(a0 as _, a1 as _, a2 as _, a3 as _, a4 as _)
                    .await
            }
            Sys::THREAD_CREATE => {
                self.sys_thread_create(a0 as _, a1.into(), a2 as _, a3 as _, a4.into())
            }
            Sys::THREAD_START => self.sys_thread_start(a0 as _, a1 as _, a2 as _, a3 as _, a4 as _),
            Sys::THREAD_START_REGS => self.sys_thread_start_regs(
                a0 as _, a1 as _, a2 as _, a3 as _, a4 as _, a5 as _, a6 as _,
            ),
            Sys::THREAD_LEGACY_YIELD => self.sys_thread_legacy_yield(a0 as _).await,
            Sys::THREAD_WRITE_STATE => {
                self.sys_thread_write_state(a0 as _, a1 as _, a2.into(), a3 as _)
            }
            Sys::THREAD_READ_STATE => {
                self.sys_thread_read_state(a0 as _, a1 as _, a2.into(), a3 as _)
            }
            Sys::THREAD_RAISE_EXCEPTION => {
                self.sys_thread_raise_exception(a0 as _, a1 as _, a2.into())
                    .await
            }
            Sys::TASK_KILL => self.sys_task_kill(a0 as _),
            Sys::THREAD_EXIT => self.sys_thread_exit(),
            Sys::PROCESS_CREATE => {
                self.sys_process_create(a0 as _, a1.into(), a2 as _, a3 as _, a4.into(), a5.into())
            }
            Sys::PROCESS_START => {
                self.sys_process_start(a0 as _, a1 as _, a2 as _, a3 as _, a4 as _, a5 as _)
            }
            Sys::PROCESS_READ_MEMORY => {
                self.sys_process_read_memory(a0 as _, a1 as _, a2.into(), a3 as _, a4.into())
            }
            Sys::PROCESS_WRITE_MEMORY => {
                self.sys_process_write_memory(a0 as _, a1 as _, a2.into(), a3 as _, a4.into())
            }
            Sys::PROCESS_EXIT => self.sys_process_exit(a0 as _),
            Sys::JOB_CREATE => self.sys_job_create(a0 as _, a1 as _, a2.into()),
            Sys::JOB_SET_POLICY => self.sys_job_set_policy(a0 as _, a1 as _, a2 as _, a3, a4 as _),
            Sys::JOB_SET_CRITICAL => self.sys_job_set_critical(a0 as _, a1 as _, a2 as _),
            Sys::TASK_SUSPEND | Sys::TASK_SUSPEND_TOKEN => {
                self.sys_task_suspend_token(a0 as _, a1.into())
            }
            Sys::CHANNEL_CREATE => self.sys_channel_create(a0 as _, a1.into(), a2.into()),
            Sys::CHANNEL_READ => self.sys_channel_read(
                a0 as _,
                a1 as _,
                a2.into(),
                a3 as _,
                a4 as _,
                a5 as _,
                a6.into(),
                a7.into(),
                false,
            ),
            Sys::CHANNEL_READ_ETC => self.sys_channel_read(
                a0 as _,
                a1 as _,
                a2.into(),
                a3 as _,
                a4 as _,
                a5 as _,
                a6.into(),
                a7.into(),
                true,
            ),
            Sys::CHANNEL_WRITE => {
                self.sys_channel_write(a0 as _, a1 as _, a2.into(), a3 as _, a4.into(), a5 as _)
                    .await
            }
            Sys::CHANNEL_WRITE_ETC => {
                self.sys_channel_write_etc(a0 as _, a1 as _, a2.into(), a3 as _, a4.into(), a5 as _)
                    .await
            }
            Sys::CHANNEL_CALL_NORETRY => {
                self.sys_channel_call_noretry(
                    a0 as _,
                    a1 as _,
                    a2.into(),
                    a3.into(),
                    a4.into(),
                    a5.into(),
                )
                .await
            }
            Sys::CHANNEL_CALL_ETC_NORETRY => {
                self.sys_channel_call_etc_noretry(
                    a0 as _,
                    a1 as _,
                    a2.into(),
                    a3.into(),
                    a4.into(),
                    a5.into(),
                )
                .await
            }
            Sys::CHANNEL_CALL_FINISH => {
                self.sys_channel_call_finish(a0.into(), a1.into(), a2.into(), a3.into())
            }
            Sys::CHANNEL_CALL_ETC_FINISH => {
                self.sys_channel_call_etc_finish(a0.into(), a1.into(), a2.into(), a3.into())
            }
            Sys::SOCKET_CREATE => self.sys_socket_create(a0 as _, a1.into(), a2.into()),
            Sys::SOCKET_WRITE => {
                self.sys_socket_write(a0 as _, a1 as _, a2.into(), a3 as _, a4.into())
            }
            Sys::SOCKET_READ => {
                self.sys_socket_read(a0 as _, a1 as _, a2.into(), a3 as _, a4.into())
            }
            Sys::SOCKET_SET_DISPOSITION => {
                self.sys_socket_set_disposition(a0 as _, a1 as _, a2 as _)
            }
            Sys::SOCKET_SHUTDOWN => self.sys_socket_shutdown(a0 as _, a1 as _),
            Sys::STREAM_CREATE => self.sys_stream_create(a0 as _, a1 as _, a2 as _, a3.into()),
            Sys::STREAM_WRITEV => {
                self.sys_stream_writev(a0 as _, a1 as _, a2.into(), a3 as _, a4.into())
            }
            Sys::STREAM_WRITEV_AT => {
                self.sys_stream_writev_at(a0 as _, a1 as _, a2 as _, a3.into(), a4 as _, a5.into())
            }
            Sys::STREAM_READV => {
                self.sys_stream_readv(a0 as _, a1 as _, a2.into(), a3 as _, a4.into())
            }
            Sys::STREAM_READV_AT => {
                self.sys_stream_readv_at(a0 as _, a1 as _, a2 as _, a3.into(), a4 as _, a5.into())
            }
            Sys::STREAM_SEEK => self.sys_stream_seek(a0 as _, a1 as _, a2 as _, a3.into()),
            Sys::FIFO_CREATE => {
                self.sys_fifo_create(a0 as _, a1 as _, a2 as _, a3.into(), a4.into())
            }
            Sys::FIFO_READ => self.sys_fifo_read(a0 as _, a1 as _, a2.into(), a3 as _, a4.into()),
            Sys::FIFO_WRITE => self.sys_fifo_write(a0 as _, a1 as _, a2.into(), a3 as _, a4.into()),
            Sys::EVENT_CREATE => self.sys_event_create(a0 as _, a1.into()),
            Sys::EVENTPAIR_CREATE => self.sys_eventpair_create(a0 as _, a1.into(), a2.into()),
            Sys::PORT_CREATE => self.sys_port_create(a0 as _, a1.into()),
            Sys::PORT_WAIT => self.sys_port_wait(a0 as _, a1.into(), a2.into()).await,
            Sys::PORT_QUEUE => self.sys_port_queue(a0 as _, a1.into()),
            Sys::PORT_CANCEL => self.sys_port_cancel(a0 as _, a1 as _, a2 as _),
            Sys::PORT_CANCEL_KEY => self.sys_port_cancel_key(a0 as _, a1 as _, a2 as _),
            Sys::FUTEX_WAIT => {
                self.sys_futex_wait(a0.into(), a1 as _, a2 as _, a3.into())
                    .await
            }
            Sys::FUTEX_WAKE => self.sys_futex_wake(a0.into(), a1 as _),
            Sys::FUTEX_REQUEUE => {
                self.sys_futex_requeue(a0.into(), a1 as _, a2 as _, a3.into(), a4 as _, a5 as _)
            }
            Sys::FUTEX_WAKE_SINGLE_OWNER => self.sys_futex_wake_single_owner(a0.into()),
            Sys::VMO_CREATE => self.sys_vmo_create(a0 as _, a1 as _, a2.into()),
            Sys::VMO_READ => self.sys_vmo_read(a0 as _, a1.into(), a2 as _, a3 as _),
            Sys::VMO_WRITE => self.sys_vmo_write(a0 as _, a1.into(), a2 as _, a3 as _),
            Sys::VMO_GET_SIZE => self.sys_vmo_get_size(a0 as _, a1.into()),
            Sys::VMO_SET_SIZE => self.sys_vmo_set_size(a0 as _, a1 as _),
            Sys::VMO_GET_STREAM_SIZE => self.sys_vmo_get_stream_size(a0 as _, a1.into()),
            Sys::VMO_SET_STREAM_SIZE => self.sys_vmo_set_stream_size(a0 as _, a1 as _),
            Sys::VMO_OP_RANGE => {
                self.sys_vmo_op_range(a0 as _, a1 as _, a2 as _, a3 as _, a4.into(), a5 as _)
            }
            Sys::VMO_REPLACE_AS_EXECUTABLE => {
                self.sys_vmo_replace_as_executable(a0 as _, a1 as _, a2.into())
            }
            Sys::VMO_CREATE_CHILD => {
                self.sys_vmo_create_child(a0 as _, a1 as _, a2 as _, a3 as _, a4.into())
            }
            Sys::VMO_CREATE_PHYSICAL => {
                self.sys_vmo_create_physical(a0 as _, a1 as _, a2 as _, a3.into())
            }
            Sys::VMO_CREATE_CONTIGUOUS => {
                self.sys_vmo_create_contiguous(a0 as _, a1 as _, a2 as _, a3.into())
            }
            Sys::VMO_SET_CACHE_POLICY => self.sys_vmo_cache_policy(a0 as _, a1 as _),
            Sys::VMAR_MAP => self.sys_vmar_map(
                a0 as _,
                a1 as _,
                a2 as _,
                a3 as _,
                a4 as _,
                a5 as _,
                a6.into(),
            ),
            Sys::VMAR_MAP_CLOCK => {
                self.sys_vmar_map_clock(a0 as _, a1 as _, a2 as _, a3 as _, a4 as _, a5.into())
            }
            Sys::VMAR_UNMAP => self.sys_vmar_unmap(a0 as _, a1 as _, a2 as _),
            Sys::VMAR_ALLOCATE => {
                self.sys_vmar_allocate(a0 as _, a1 as _, a2 as _, a3 as _, a4.into(), a5.into())
            }
            Sys::VMAR_PROTECT => self.sys_vmar_protect(a0 as _, a1 as _, a2 as _, a3 as _),
            Sys::VMAR_DESTROY => self.sys_vmar_destroy(a0 as _),
            Sys::CPRNG_DRAW_ONCE => self.sys_cprng_draw_once(a0.into(), a1 as _),
            Sys::NANOSLEEP => self.sys_nanosleep(a0.into()).await,
            Sys::CLOCK_CREATE => self.sys_clock_create(a0 as _, a1.into(), a2.into()),
            Sys::CLOCK_GET => self.sys_clock_get(a0 as _, a1.into()),
            Sys::CLOCK_READ => self.sys_clock_read(a0 as _, a1.into()),
            Sys::CLOCK_ADJUST => self.sys_clock_adjust(a0 as _, a1 as _, a2 as _),
            Sys::CLOCK_UPDATE => self.sys_clock_update(a0 as _, a1 as _, a2.into()),
            Sys::TIMER_CREATE => self.sys_timer_create(a0 as _, a1 as _, a2.into()),
            Sys::DEBUG_WRITE => self.sys_debug_write(a0.into(), a1 as _),
            Sys::DEBUGLOG_CREATE => self.sys_debuglog_create(a0 as _, a1 as _, a2.into()),
            Sys::DEBUGLOG_WRITE => self.sys_debuglog_write(a0 as _, a1 as _, a2.into(), a3 as _),
            Sys::RESOURCE_CREATE => self.sys_resource_create(
                a0 as _,
                a1 as _,
                a2 as _,
                a3 as _,
                a4.into(),
                a5 as _,
                a6.into(),
            ),
            Sys::SYSTEM_GET_EVENT => self.sys_system_get_event(a0 as _, a1 as _, a2.into()),
            Sys::SYSTEM_POWERCTL => self.sys_system_powerctl(a0 as _, a1 as _, a2),
            Sys::TIMER_SET => self.sys_timer_set(a0 as _, a1.into(), a2 as _),
            Sys::TIMER_CANCEL => self.sys_timer_cancel(a0 as _),
            Sys::DEBUG_READ => {
                self.sys_debug_read(a0 as _, a1.into(), a2 as _, a3.into())
                    .await
            }
            Sys::TASK_CREATE_EXCEPTION_CHANNEL => {
                self.sys_create_exception_channel(a0 as _, a1 as _, a2.into())
            }
            Sys::IOMMU_CREATE => {
                self.sys_iommu_create(a0 as _, a1 as _, a2.into(), a3 as _, a4.into())
            }
            Sys::BTI_CREATE => self.sys_bti_create(a0 as _, a1 as _, a2 as _, a3.into()),
            Sys::BTI_PIN => self.sys_bti_pin(
                a0 as _,
                a1 as _,
                a2 as _,
                a3 as _,
                a4 as _,
                a5.into(),
                a6 as _,
                a7.into(),
            ),
            Sys::PMT_UNPIN => self.sys_pmt_unpin(a0 as _),
            Sys::BTI_RELEASE_QUARANTINE => self.sys_bti_release_quarantine(a0 as _),
            Sys::VMAR_UNMAP_HANDLE_CLOSE_THREAD_EXIT => self
                .sys_vmar_unmap(a0 as _, a1 as _, a2 as _)
                .and_then(|_| {
                    let _ = self.sys_handle_close(a3 as _);
                    self.sys_thread_exit()
                }),
            Sys::FUTEX_WAKE_HANDLE_CLOSE_THREAD_EXIT => {
                // atomic_store_explicit(value_ptr, new_value, memory_order_release)
                // The store used to go through `as_ref()` with no check at
                // all: a word anywhere, the kernel's own memory included,
                // was written as the kernel. Zircon's vDSO does this store
                // in user mode, where a bad word faults the caller; here a
                // bad word skips the store and the wake, and the thread
                // still exits.
                let value_ptr = UserInPtr::<AtomicI32>::from(a0);
                if futex::check_futex_word(
                    self.thread.proc(),
                    &value_ptr,
                    kernel_hal::MMUFlags::WRITE,
                )
                .is_ok()
                {
                    value_ptr.as_ref().store(a2 as i32, Ordering::Release);
                    let _ = self.sys_futex_wake(a0.into(), a1 as _);
                }
                let _ = self.sys_handle_close(a3 as _);
                self.sys_thread_exit()
            }
            Sys::OBJECT_GET_CHILD => {
                self.sys_object_get_child(a0 as _, a1 as _, a2 as _, a3.into())
            }
            Sys::PC_FIRMWARE_TABLES => self.sys_pc_firmware_tables(a0 as _, a1.into(), a2.into()),
            Sys::PCI_ADD_SUBTRACT_IO_RANGE => {
                self.sys_pci_add_subtract_io_range(a0 as _, a1 != 0, a2 as _, a3 as _, a4 != 0)
            }
            Sys::PCI_CFG_PIO_RW => self.sys_pci_cfg_pio_rw(
                a0 as _,
                a1 as _,
                a2 as _,
                a3 as _,
                a4 as _,
                a5.into(),
                a6 as _,
                a7 != 0,
            ),
            Sys::PCI_INIT => self.sys_pci_init(a0 as _, a1 as _, a2 as _),
            Sys::PCI_GET_NTH_DEVICE => {
                self.sys_pci_get_nth_device(a0 as _, a1 as _, a2.into(), a3.into())
            }
            Sys::PCI_MAP_INTERRUPT => self.sys_pci_map_interrupt(a0 as _, a1 as _, a2.into()),
            Sys::PCI_GET_BAR => self.sys_pci_get_bar(a0 as _, a1 as _, a2.into(), a3.into()),
            Sys::PCI_ENABLE_BUS_MASTER => self.sys_pci_enable_bus_master(a0 as _, a1 != 0),
            Sys::PCI_QUERY_IRQ_MODE => self.sys_pci_query_irq_mode(a0 as _, a1 as _, a2.into()),
            Sys::PCI_SET_IRQ_MODE => self.sys_pci_set_irq_mode(a0 as _, a1 as _, a2 as _),
            Sys::PCI_CONFIG_READ => self.sys_pci_config_read(a0 as _, a1 as _, a2 as _, a3.into()),
            Sys::PCI_CONFIG_WRITE => self.sys_pci_config_write(a0 as _, a1 as _, a2 as _, a3 as _),
            Sys::INTERRUPT_CREATE => {
                self.sys_interrupt_create(a0 as _, a1 as _, a2 as _, a3.into())
            }
            Sys::INTERRUPT_BIND => self.sys_interrupt_bind(a0 as _, a1 as _, a2 as _, a3 as _),
            Sys::INTERRUPT_TRIGGER => self.sys_interrupt_trigger(a0 as _, a1 as _, a2 as _),
            Sys::INTERRUPT_ACK => self.sys_interrupt_ack(a0 as _),
            Sys::INTERRUPT_DESTROY => self.sys_interrupt_destroy(a0 as _),
            Sys::INTERRUPT_WAIT => self.sys_interrupt_wait(a0 as _, a1.into()).await,
            Sys::EXCEPTION_GET_THREAD => self.sys_exception_get_thread(a0 as _, a1.into()),
            Sys::EXCEPTION_GET_PROCESS => self.sys_exception_get_process(a0 as _, a1.into()),
            Sys::IOPORTS_REQUEST => {
                warn!("ioports.request: skip");
                Ok(())
            }
            #[cfg(feature = "hypervisor")]
            Sys::GUEST_CREATE => self.sys_guest_create(a0 as _, a1 as _, a2.into(), a3.into()),
            #[cfg(feature = "hypervisor")]
            Sys::GUEST_SET_TRAP => {
                self.sys_guest_set_trap(a0 as _, a1 as _, a2 as _, a3 as _, a4 as _, a5 as _)
            }
            #[cfg(feature = "hypervisor")]
            Sys::VCPU_CREATE => self.sys_vcpu_create(a0 as _, a1 as _, a2 as _, a3.into()),
            #[cfg(feature = "hypervisor")]
            Sys::VCPU_RESUME => self.sys_vcpu_resume(a0 as _, a1.into()),
            #[cfg(feature = "hypervisor")]
            Sys::VCPU_INTERRUPT => self.sys_vcpu_interrupt(a0 as _, a1 as _),
            #[cfg(feature = "hypervisor")]
            Sys::VCPU_READ_STATE => self.sys_vcpu_read_state(a0 as _, a1 as _, a2.into(), a3 as _),
            #[cfg(feature = "hypervisor")]
            Sys::VCPU_WRITE_STATE => self.sys_vcpu_write_state(a0 as _, a1 as _, a2, a3 as _),
            _ => {
                error!("syscall unimplemented: {:?}", sys_type);
                Err(ZxError::NOT_SUPPORTED)
            }
        };
        info!("{}|{} {:?} <= {:?}", proc_name, thread_name, sys_type, ret);
        syscall_status(ret.map(|_| 0))
    }
}

/// The value userspace reads out of the return register.
///
/// A Zircon status is an `int32_t`: zero is success and every error is
/// negative, so the positive half is free and a handful of syscalls
/// (`zx_debuglog_read`) answer with a byte count there instead. Both shapes go
/// through here, so the sign convention is written once.
fn syscall_status(ret: ZxResult<usize>) -> isize {
    match ret {
        // A count too big for the positive half of the status word would read as
        // an error code. Nothing can produce one today, but answering with a
        // truncated count would be a lie and answering with a wrapped one a
        // bogus error.
        Ok(n) if n > i32::MAX as usize => ZxError::OUT_OF_RANGE as isize,
        Ok(n) => n as isize,
        Err(err) => err as isize,
    }
}

/// The sign convention of the return register, which every syscall's answer goes
/// through and nothing checked.
#[cfg(test)]
mod syscall_status_tests {
    use super::*;

    #[test]
    fn success_is_zero_and_a_count_is_itself() {
        assert_eq!(syscall_status(Ok(0)), 0);
        assert_eq!(syscall_status(Ok(1)), 1);
        assert_eq!(syscall_status(Ok(224)), 224);
        assert_eq!(syscall_status(Ok(i32::MAX as usize)), i32::MAX as isize);
    }

    /// Every error is negative, so no count can be read as one and no error as a
    /// count. This is the whole reason a byte count may ride in the status word.
    #[test]
    fn errors_are_negative_and_counts_are_not() {
        for err in [
            ZxError::INTERNAL,
            ZxError::NOT_SUPPORTED,
            ZxError::INVALID_ARGS,
            ZxError::BUFFER_TOO_SMALL,
            ZxError::SHOULD_WAIT,
            ZxError::BAD_HANDLE,
            ZxError::ACCESS_DENIED,
        ] {
            let status = syscall_status(Err(err));
            assert!(status < 0, "{:?} is not a negative status", err);
            assert_eq!(status, err as isize);
        }
    }

    /// A count that does not fit the positive half of the status word is refused
    /// rather than truncated or wrapped: on a 64-bit kernel `n as isize` keeps
    /// the high bits, and the caller would read a large count as a wild error
    /// code.
    #[test]
    fn a_count_too_big_for_the_status_word_is_an_error() {
        for n in [
            i32::MAX as usize + 1,
            u32::MAX as usize,
            usize::MAX,
            0x1_0000_0000,
        ] {
            assert_eq!(
                syscall_status(Ok(n)),
                ZxError::OUT_OF_RANGE as isize,
                "{:#x} was not refused",
                n
            );
        }
    }
}
