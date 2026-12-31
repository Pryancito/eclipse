//! Native AIO through the syscalls, for what LTP's `io_setup02`,
//! `io_submit03`, `io_submit04` and `io_cancel01` found wrong (#3518).
//!
//! Written from what Linux answers (`fs/aio.c`), not from those tests:
//!
//! - The context id is the address of the ring, and 0 is the value every
//!   program uses for "no context". A ring placed at address 0 gave a
//!   context a program could never name; the ring now goes where `mmap`
//!   would put it, never below `mmap_min_addr`.
//! - `io_setup` with more events than a ring of 256 MiB holds (`-1` as a
//!   `u32`) is a bad argument, `EINVAL`, not a limit reached.
//! - `io_cancel` reads the request's key before it looks at the context:
//!   a bad `iocb` is `EFAULT`.
//! - A read of an empty pipe with `RWF_NOWAIT` completes with `EAGAIN`
//!   (its event's `res`), and a pipe that has data is read from its head,
//!   with no offset to refuse (`ESPIPE`).
//!
//! Fixed pids live in 63_70x here.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use linux_object::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, ROOT_JOB};

fn a_process(pid: KoID) -> Arc<Process> {
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "aio", LinuxProcess::new(RamFS::new(), 0))
        .unwrap()
}

/// `io_setup(nr, &ctx)` and the context it handed back.
fn setup(sys: &Syscall<'_>, nr: u32) -> LxResult<u64> {
    let mut ctx = 0u64;
    sys.sys_io_setup(nr, (&mut ctx as *mut u64 as usize).into())?;
    Ok(ctx)
}

/// A pipe's two ends.
fn a_pipe(sys: &Syscall<'_>) -> (u32, u32) {
    let mut fds = [0i32; 2];
    sys.sys_pipe2((&mut fds as *mut [i32; 2] as usize).into(), 0)
        .expect("a pipe");
    (fds[0] as u32, fds[1] as u32)
}

/// Submit one request and reap its event.
async fn submit_and_reap(sys: &Syscall<'_>, ctx: u64, cb: &Iocb) -> (SysResult, Option<IoEvent>) {
    let list = [cb as *const Iocb as u64];
    let got = sys
        .sys_io_submit(ctx as usize, 1, list.as_ptr() as usize)
        .await;
    if got != Ok(1) {
        return (got, None);
    }
    let mut ev = [IoEvent::default(); 1];
    let n = sys
        .sys_io_getevents(ctx as usize, 1, 1, ev.as_mut_ptr() as usize, 0)
        .await;
    assert_eq!(n, Ok(1), "the request's event");
    (got, Some(ev[0]))
}

#[test]
fn the_context_id_is_never_the_no_context_zero() {
    let proc = a_process(63_700);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let ctx = setup(sys, 8).expect("a context");
            assert_ne!(ctx, 0, "0 is \"no context\" to every program");
            assert!(
                ctx as usize >= crate::vm::MMAP_MIN_ADDR,
                "the ring sits where mmap would put it: {:#x}",
                ctx
            );
            // And 0 itself is no context at all.
            let cb = Iocb::default();
            let list = [&cb as *const Iocb as u64];
            assert_eq!(
                sys.sys_io_submit(0, 1, list.as_ptr() as usize).await,
                Err(LxError::EINVAL)
            );
            assert_eq!(sys.sys_io_destroy(ctx as usize), Ok(0));
        })
    });
}

#[test]
fn more_events_than_a_ring_holds_is_einval_not_eagain() {
    let proc = a_process(63_701);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            assert_eq!(setup(sys, u32::MAX), Err(LxError::EINVAL));
            assert_eq!(setup(sys, 0), Err(LxError::EINVAL));
            // Past `aio-max-nr` but inside a ring: a limit, `EAGAIN`.
            assert_eq!(setup(sys, AIO_MAX_NR as u32 + 1), Err(LxError::EAGAIN));
        })
    });
}

#[test]
fn io_cancel_reads_the_key_first_so_a_bad_iocb_is_efault() {
    let proc = a_process(63_702);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let ctx = setup(sys, 4).expect("a context") as usize;
            // An `iocb` whose key would be read at address 0.
            let bad = 0usize.wrapping_sub(IOCB_KEY_OFFSET);
            let mut res = IoEvent::default();
            let out = &mut res as *mut IoEvent as usize;
            assert_eq!(sys.sys_io_cancel(ctx, bad, out), Err(LxError::EFAULT));
            // With no context either: the key is still read first.
            assert_eq!(sys.sys_io_cancel(0, bad, out), Err(LxError::EFAULT));
            // A readable request of a context that has nothing pending.
            let cb = Iocb::default();
            let good = &cb as *const Iocb as usize;
            assert_eq!(sys.sys_io_cancel(ctx, good, out), Err(LxError::EINVAL));
            assert_eq!(sys.sys_io_destroy(ctx), Ok(0));
        })
    });
}

#[test]
fn a_pipe_is_read_from_its_head_and_nowait_on_an_empty_one_is_eagain() {
    let proc = a_process(63_703);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let ctx = setup(sys, 4).expect("a context");
            let (rd, wr) = a_pipe(sys);
            let mut buf = [0u8; 8];
            let read = Iocb {
                data: 7,
                opcode: CMD_PREAD,
                fildes: rd,
                buf: buf.as_mut_ptr() as u64,
                nbytes: buf.len() as u64,
                rw_flags: RWF_NOWAIT,
                ..Default::default()
            };
            let (got, ev) = submit_and_reap(sys, ctx, &read).await;
            assert_eq!(got, Ok(1), "taken: the error is the request's");
            let ev = ev.unwrap();
            assert_eq!(ev.data, 7);
            assert_eq!(ev.res, -(LxError::EAGAIN as i64), "nothing to read yet");

            // A write at "offset 5" of a pipe goes to its tail: a pipe has
            // no offset, and none is refused.
            let msg = *b"hello";
            let write = Iocb {
                opcode: CMD_PWRITE,
                fildes: wr,
                buf: msg.as_ptr() as u64,
                nbytes: msg.len() as u64,
                offset: 5,
                ..Default::default()
            };
            let (_, ev) = submit_and_reap(sys, ctx, &write).await;
            assert_eq!(ev.unwrap().res, 5, "not ESPIPE");
            let (_, ev) = submit_and_reap(sys, ctx, &read).await;
            assert_eq!(ev.unwrap().res, 5);
            assert_eq!(&buf[..5], b"hello");
            assert_eq!(sys.sys_io_destroy(ctx as usize), Ok(0));
        })
    });
}
