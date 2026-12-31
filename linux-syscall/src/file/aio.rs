//! Native AIO: `io_setup`, `io_destroy`, `io_submit`, `io_getevents`,
//! `io_pgetevents` and `io_cancel` (`fs/aio.c`).
//!
//! A request is carried out when it is submitted, through the same calls a
//! `pread`/`pwrite`/`fsync` takes, and its completion is queued on the
//! context (`linux_object::aio`). That is what Linux does for a buffered
//! file, and nothing a program can see tells it apart for a direct one: the
//! event is there when `io_getevents` asks.
//!
//! The context id is the address of a range mapped into the process, as in
//! Linux, because libaio reads the completion ring there before it makes a
//! syscall. The range here is zeros: its `magic` is not `AIO_RING_MAGIC`,
//! so libaio always asks the kernel.

use super::*;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use linux_object::aio::{AioCtx, IoEvent};
use linux_object::fs::EventFd;
use linux_object::time::TimeSpec;
use lock::Mutex;

const PAGE_SIZE: usize = 4096;

/// `aio-max-nr`: the most events one context may be set up for.
pub(crate) const AIO_MAX_NR: usize = 65536;

/// The opcodes (`IOCB_CMD_*`).
const CMD_PREAD: u16 = 0;
const CMD_PWRITE: u16 = 1;
const CMD_FSYNC: u16 = 2;
const CMD_FDSYNC: u16 = 3;
#[cfg(test)]
const CMD_NOOP: u16 = 6;
const CMD_PREADV: u16 = 7;
const CMD_PWRITEV: u16 = 8;
/// `IOCB_FLAG_RESFD`, `IOCB_FLAG_IOPRIO`.
const FLAG_RESFD: u32 = 1;
/// `RWF_NOWAIT`.
const RWF_NOWAIT: u32 = 0x8;
/// Where `aio_key` sits in a `struct iocb`: after `aio_data`.
const IOCB_KEY_OFFSET: usize = 8;

/// What a stream must be ready for so an `opcode` does not wait.
fn stream_events(opcode: u16) -> PollEvents {
    match opcode {
        CMD_PREAD | CMD_PREADV => PollEvents::IN,
        _ => PollEvents::OUT,
    }
}
const FLAG_IOPRIO: u32 = 2;

/// `struct iocb`, as the x86_64/aarch64/riscv64 ABI lays it out (little
/// endian: `aio_key` before `aio_rw_flags`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Iocb {
    pub data: u64,
    pub key: u32,
    pub rw_flags: u32,
    pub opcode: u16,
    pub reqprio: i16,
    pub fildes: u32,
    pub buf: u64,
    pub nbytes: u64,
    pub offset: i64,
    pub reserved2: u64,
    pub flags: u32,
    pub resfd: u32,
}

/// What `io_submit_one` refuses before any I/O, in its order: a reserved
/// word that is not zero, an unknown flag, a length or an offset past
/// `ssize_t`, an unknown opcode. Pure.
pub(crate) fn iocb_precheck(cb: &Iocb) -> LxResult<()> {
    if cb.reserved2 != 0 {
        return Err(LxError::EINVAL);
    }
    if cb.flags & !(FLAG_RESFD | FLAG_IOPRIO) != 0 {
        return Err(LxError::EINVAL);
    }
    if cb.nbytes as i64 != cb.nbytes as isize as i64
        || (cb.nbytes as i64) < 0
        || cb.offset.checked_add(cb.nbytes as i64).is_none()
    {
        return Err(LxError::EINVAL);
    }
    match cb.opcode {
        CMD_PREAD | CMD_PWRITE | CMD_FSYNC | CMD_FDSYNC | CMD_PREADV | CMD_PWRITEV => Ok(()),
        // `IOCB_CMD_POLL` needs a wait this queue does not have; `NOOP` is
        // `EINVAL` in Linux too.
        _ => Err(LxError::EINVAL),
    }
}

/// Whether an error of the operation is the submission's (returned by
/// `io_submit`) or the request's (its event's `res`): `aio_read` and
/// `aio_write` return the descriptor's mode, a bad vector and a range
/// `rw_verify_area` refuses, and complete with anything the I/O itself said.
fn refused_at_submit(e: LxError) -> bool {
    matches!(e, LxError::EBADF | LxError::EINVAL | LxError::EFAULT)
}

impl Syscall<'_> {
    /// `io_setup(nr_events, ctxp)`.
    pub fn sys_io_setup(&self, nr_events: u32, mut ctxp: UserInOutPtr<u64>) -> SysResult {
        let old = ctxp.read()?;
        if old != 0 || nr_events == 0 {
            return Err(LxError::EINVAL);
        }
        // `ioctx_alloc`: more events than a ring of 256 MiB holds is a bad
        // argument, not a limit reached (LTP io_setup02 asks with -1).
        if nr_events > 0x1000_0000 / 32 {
            return Err(LxError::EINVAL);
        }
        let nr = nr_events as usize;
        if nr > AIO_MAX_NR {
            return Err(LxError::EAGAIN);
        }
        // The ring: a 32-byte header and one 32-byte event per slot.
        let len = ((nr + 1) * 32 + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        let addr = self.map_aio_ring(len)?;
        let ctx = Arc::new(AioCtx {
            max: nr,
            len,
            events: Mutex::new(VecDeque::new()),
        });
        if let Err(e) = ctxp.write(addr as u64) {
            let _ = self.sys_munmap(addr, len);
            return Err(e.into());
        }
        self.linux_process().aio().insert(addr, ctx);
        Ok(0)
    }

    /// A private, read-only range of `len` zero bytes for a context's id.
    fn map_aio_ring(&self, len: usize) -> LxResult<usize> {
        let proc = self.thread.proc();
        let vmar = proc.vmar();
        let vmo = zircon_object::vm::VmObject::new_paged(pages(len));
        let flags = zircon_object::vm::MMUFlags::READ | zircon_object::vm::MMUFlags::USER;
        // Where `mmap` would put it: never below `mmap_min_addr`. Placed by
        // the VMAR's own first fit from 0, a static binary's ring landed at
        // address 0, and `io_setup` handed back the context id 0, which is
        // the one every program uses for "no context" (LTP io_submit03).
        let addr = vmar
            .map_ext_within(
                None,
                vmo,
                0,
                len,
                flags,
                flags,
                false,
                false,
                false,
                crate::vm::MMAP_MIN_ADDR,
                self.task_max(),
            )
            .map_err(|_| LxError::ENOMEM)?;
        Ok(addr)
    }

    /// `io_destroy(ctx)`: the context and its range go; events not reaped
    /// are lost.
    pub fn sys_io_destroy(&self, ctx: usize) -> SysResult {
        let Some(c) = self.linux_process().aio().remove(ctx) else {
            return Err(LxError::EINVAL);
        };
        let _ = self.sys_munmap(ctx, c.len);
        Ok(0)
    }

    /// `io_cancel(ctx, iocb, result)`: every request here is finished when
    /// `io_submit` returns, so none is ever there to cancel.
    ///
    /// The request's key is read first, as `io_cancel` does with `get_user`
    /// before it looks the context up: a bad `iocb` is `EFAULT` whatever the
    /// context (LTP io_cancel01).
    pub fn sys_io_cancel(&self, ctx: usize, iocb: usize, _result: usize) -> SysResult {
        let _ = UserInPtr::<u32>::from(iocb.wrapping_add(IOCB_KEY_OFFSET)).read()?;
        if self.linux_process().aio().get(ctx).is_none() {
            return Err(LxError::EINVAL);
        }
        Err(LxError::EINVAL)
    }

    /// `io_submit(ctx, nr, iocbpp)`: how many of the `nr` were taken, or
    /// the first one's error when none was.
    pub async fn sys_io_submit(&self, ctx: usize, nr: isize, iocbpp: usize) -> SysResult {
        if nr < 0 {
            return Err(LxError::EINVAL);
        }
        let Some(c) = self.linux_process().aio().get(ctx) else {
            return Err(LxError::EINVAL);
        };
        let nr = (nr as usize).min(c.max);
        let mut done = 0;
        for i in 0..nr {
            let r = self.submit_one(&c, iocbpp + i * 8).await;
            if let Err(e) = r {
                return if done == 0 { Err(e) } else { Ok(done) };
            }
            done += 1;
        }
        Ok(done)
    }

    async fn submit_one(&self, c: &AioCtx, slot: usize) -> LxResult<()> {
        let user = UserInPtr::<u64>::from(slot).read()? as usize;
        let cb = UserInPtr::<Iocb>::from(user).read()?;
        iocb_precheck(&cb)?;
        if c.events.lock().len() >= c.max {
            return Err(LxError::EAGAIN);
        }
        let proc = self.linux_process();
        let notify = if cb.flags & FLAG_RESFD != 0 {
            let f = proc.get_file_like((cb.resfd as usize).into())?;
            let Ok(efd) = f.clone().downcast_arc::<EventFd>() else {
                return Err(LxError::EINVAL);
            };
            Some(efd)
        } else {
            None
        };
        let fd: FileDesc = (cb.fildes as usize).into();
        let file = proc.get_file_like(fd)?;
        // A pipe or a socket has no offset: `aio_read`/`aio_write` go to its
        // `read_iter`/`write_iter` at the stream's head, and `RWF_NOWAIT`
        // completes with `EAGAIN` what would wait (LTP io_submit04).
        let stream = self.is_stream(&file);
        let nowait = cb.rw_flags & RWF_NOWAIT != 0;
        let would_wait = |opcode| {
            !file
                .poll(stream_events(opcode))
                .is_ok_and(|s| match opcode {
                    CMD_PREAD | CMD_PREADV => s.read || s.hangup || s.error,
                    _ => s.write || s.error,
                })
        };
        let res = match cb.opcode {
            CMD_PREAD | CMD_PREADV | CMD_PWRITE | CMD_PWRITEV
                if stream && nowait && would_wait(cb.opcode) =>
            {
                Err(LxError::EAGAIN)
            }
            CMD_PREAD if stream => {
                self.sys_read(fd, (cb.buf as usize).into(), cb.nbytes as usize)
                    .await
            }
            CMD_PWRITE if stream => {
                self.sys_write(fd, (cb.buf as usize).into(), cb.nbytes as usize)
                    .await
            }
            CMD_PREADV if stream => {
                self.sys_readv(fd, (cb.buf as usize).into(), cb.nbytes as usize)
                    .await
            }
            CMD_PWRITEV if stream => {
                self.sys_writev(fd, (cb.buf as usize).into(), cb.nbytes as usize)
                    .await
            }
            CMD_PREAD => {
                self.sys_pread(
                    fd,
                    (cb.buf as usize).into(),
                    cb.nbytes as usize,
                    cb.offset as u64,
                )
                .await
            }
            CMD_PWRITE => {
                self.sys_pwrite(
                    fd,
                    (cb.buf as usize).into(),
                    cb.nbytes as usize,
                    cb.offset as u64,
                )
                .await
            }
            CMD_PREADV => {
                self.sys_preadv2(
                    fd,
                    (cb.buf as usize).into(),
                    cb.nbytes as usize,
                    cb.offset,
                    cb.rw_flags as usize,
                )
                .await
            }
            CMD_PWRITEV => {
                self.sys_pwritev2(
                    fd,
                    (cb.buf as usize).into(),
                    cb.nbytes as usize,
                    cb.offset,
                    cb.rw_flags as usize,
                )
                .await
            }
            CMD_FSYNC | CMD_FDSYNC => {
                // `aio_fsync`: no buffer, no offset, no length, no flags.
                if cb.buf != 0 || cb.nbytes != 0 || cb.offset != 0 || cb.rw_flags != 0 {
                    return Err(LxError::EINVAL);
                }
                if cb.opcode == CMD_FSYNC {
                    self.sys_fsync(fd).await
                } else {
                    self.sys_fdatasync(fd).await
                }
            }
            _ => return Err(LxError::EINVAL),
        };
        let res = match res {
            Ok(n) => n as i64,
            Err(e) if refused_at_submit(e) => return Err(e),
            Err(e) => -(e as i64),
        };
        c.events.lock().push_back(IoEvent {
            data: cb.data,
            obj: user as u64,
            res,
            res2: 0,
        });
        if let Some(efd) = notify {
            efd.signal(1);
        }
        Ok(())
    }

    /// `io_getevents(ctx, min_nr, nr, events, timeout)`.
    pub async fn sys_io_getevents(
        &self,
        ctx: usize,
        min_nr: isize,
        nr: isize,
        events: usize,
        timeout: usize,
    ) -> SysResult {
        let Some(c) = self.linux_process().aio().get(ctx) else {
            return Err(LxError::EINVAL);
        };
        if min_nr < 0 || nr < 0 || min_nr > nr {
            return Err(LxError::EINVAL);
        }
        let deadline = if timeout == 0 {
            None
        } else {
            let ts = UserInPtr::<TimeSpec>::from(timeout).read()?;
            Some(kernel_hal::timer::deadline_after(ts.try_into_duration()?))
        };
        let (min_nr, nr) = (min_nr as usize, nr as usize);
        let mut out: Vec<IoEvent> = Vec::new();
        loop {
            {
                let mut q = c.events.lock();
                while out.len() < nr {
                    match q.pop_front() {
                        Some(e) => out.push(e),
                        None => break,
                    }
                }
            }
            if out.len() >= min_nr || nr == 0 {
                break;
            }
            let now = kernel_hal::timer::timer_now();
            if deadline.is_some_and(|d| now >= d) {
                break;
            }
            // Nothing here completes later than its submission, so what is
            // waited for can only come from another thread's `io_submit`.
            let tick = now + core::time::Duration::from_millis(10);
            let until = deadline.map_or(tick, |d| d.min(tick));
            if let Err(e) =
                linux_object::process::interruptible_sleep_until(self.thread, until).await
            {
                if out.is_empty() {
                    return Err(e);
                }
                break;
            }
        }
        let n = out.len();
        if n > 0 {
            if let Err(e) = UserOutPtr::<IoEvent>::from(events).write_array(&out) {
                // Put them back: a fault loses nothing.
                let mut q = c.events.lock();
                for ev in out.into_iter().rev() {
                    q.push_front(ev);
                }
                return Err(e.into());
            }
        }
        Ok(n)
    }
}

/// Pages in `len` bytes.
fn pages(len: usize) -> usize {
    len.div_ceil(PAGE_SIZE)
}

#[cfg(test)]
mod syscall_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_iocb_is_the_64_bytes_of_the_uapi() {
        assert_eq!(core::mem::size_of::<Iocb>(), 64);
        assert_eq!(core::mem::size_of::<IoEvent>(), 32);
    }

    #[test]
    fn what_io_submit_one_refuses_before_any_io() {
        let ok = Iocb {
            opcode: CMD_PREAD,
            nbytes: 4096,
            ..Default::default()
        };
        assert_eq!(iocb_precheck(&ok), Ok(()));
        for bad in [
            Iocb { reserved2: 1, ..ok },
            Iocb { flags: 4, ..ok },
            Iocb {
                opcode: CMD_NOOP,
                ..ok
            },
            Iocb { opcode: 5, ..ok },
            Iocb { opcode: 42, ..ok },
            Iocb {
                nbytes: u64::MAX,
                ..ok
            },
            Iocb {
                offset: i64::MAX,
                ..ok
            },
        ] {
            assert_eq!(iocb_precheck(&bad), Err(LxError::EINVAL), "{:?}", bad);
        }
    }
}
