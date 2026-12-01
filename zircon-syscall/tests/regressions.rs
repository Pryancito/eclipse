use kernel_hal::MMUFlags;
use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
};
use zircon_object::{
    dev::{Resource, ResourceFlags, ResourceKind},
    ipc::Channel,
    object::{Handle, KernelObject, Rights},
    signal::Event,
    task::{CurrentThread, Job, Process, Thread, ThreadFn, ThreadState},
    vm::{VmObject, PAGE_SIZE},
    ZxError,
};
use zircon_syscall::Syscall;

// Thread::start invokes the callback synchronously, providing a CurrentThread
// with a real process address space for syscall pointer validation.
type ThreadFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
fn finish_thread(ct: CurrentThread) -> ThreadFuture {
    Box::pin(async move { drop(ct) })
}
fn with_test_thread(f: ThreadFn) {
    let proc = Process::create(&Job::root(), "syscall-regression").unwrap();
    Thread::create(&proc, "syscall-regression")
        .unwrap()
        .start(f)
        .unwrap();
}
fn map_user_memory(ct: &CurrentThread) -> usize {
    let vmo = VmObject::new_paged(20);
    ct.proc()
        .vmar()
        .map(
            None,
            vmo,
            0,
            20 * PAGE_SIZE,
            MMUFlags::USER | MMUFlags::READ | MMUFlags::WRITE,
        )
        .unwrap()
}
#[repr(C)]
struct ChannelCallArgs {
    wr_bytes: usize,
    wr_handles: usize,
    rd_bytes: usize,
    rd_handles: usize,
    wr_num_bytes: u32,
    wr_num_handles: u32,
    rd_num_bytes: u32,
    rd_num_handles: u32,
}
fn poll_call(sc: &mut Syscall<'_>, h: u32, base: usize) -> Poll<isize> {
    let mut f = Box::pin(sc.syscall(
        4,
        [
            h as usize,
            0,
            i64::MAX as usize,
            base,
            base + 128,
            base + 132,
            0,
            0,
        ],
    ));
    f.as_mut().poll(&mut Context::from_waker(Waker::noop()))
}
#[test]
fn call_etc_rejects_oversized_message() {
    with_test_thread(|ct| {
        let base = map_user_memory(&ct);
        let (a, b) = Channel::create();
        let h = ct
            .proc()
            .add_handle(Handle::new(a, Rights::DEFAULT_CHANNEL))
            .unwrap();
        unsafe {
            (base as *mut ChannelCallArgs).write(ChannelCallArgs {
                wr_bytes: base + 4096,
                wr_handles: 0,
                rd_bytes: base + 256,
                rd_handles: 0,
                wr_num_bytes: 65537,
                wr_num_handles: 0,
                rd_num_bytes: 4,
                rd_num_handles: 0,
            });
        }
        let mut sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        let result = poll_call(&mut sc, h, base);
        let delivered = b.read().ok().map(|m| m.data.len());
        assert_eq!(
            result,
            Poll::Ready(ZxError::OUT_OF_RANGE as isize),
            "delivered={:?}",
            delivered
        );
        Box::pin(async move { drop(ct) })
    });
}
#[test]
fn call_etc_closes_moved_handle_on_wrong_type() {
    with_test_thread(|ct| {
        let base = map_user_memory(&ct);
        let (a, _b) = Channel::create();
        let h = ct
            .proc()
            .add_handle(Handle::new(a, Rights::DEFAULT_CHANNEL))
            .unwrap();
        let event = ct
            .proc()
            .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
            .unwrap();
        unsafe {
            (base as *mut ChannelCallArgs).write(ChannelCallArgs {
                wr_bytes: base + 4096,
                wr_handles: base + 256,
                rd_bytes: base + 512,
                rd_handles: 0,
                wr_num_bytes: 4,
                wr_num_handles: 1,
                rd_num_bytes: 4,
                rd_num_handles: 0,
            });
            ((base + 256) as *mut [u32; 5]).write([
                0,
                event,
                u32::MAX,
                Rights::SAME_RIGHTS.bits(),
                0,
            ]);
        }
        let mut sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        assert_eq!(
            poll_call(&mut sc, h, base),
            Poll::Ready(ZxError::WRONG_TYPE as isize)
        );
        assert!(
            ct.proc().get_object::<Event>(event).is_err(),
            "MOVE handle still valid after WRONG_TYPE"
        );
        Box::pin(async move { drop(ct) })
    });
}
/// `zx_vmo_replace_as_executable` takes a `ZX_RSRC_KIND_SYSTEM` resource whose
/// base is `ZX_RSRC_SYSTEM_VMEX_BASE` (zircon `vmo.cc`,
/// `validate_ranged_resource(vmex, ZX_RSRC_KIND_SYSTEM,
/// ZX_RSRC_SYSTEM_VMEX_BASE, 1)`); any other SYSTEM resource is
/// `ZX_ERR_OUT_OF_RANGE`. The `out` pointer is in mapped user memory, so
/// that check is the only one that can refuse the call: with a host stack
/// address it would fail on `out` alone, whether or not the resource was
/// checked at all.
#[test]
fn unrelated_system_resource_cannot_authorize_vmex() {
    with_test_thread(|ct| {
        let base = map_user_memory(&ct);
        let out = base + 64;
        unsafe { (out as *mut u32).write(0xdead_beef) };
        let system = |name: &str, base: usize| {
            ct.proc()
                .add_handle(Handle::new(
                    Resource::create(name, ResourceKind::SYSTEM, base, 1, ResourceFlags::empty()),
                    Rights::DEFAULT_RESOURCE,
                ))
                .unwrap()
        };
        let vmo = ct
            .proc()
            .add_handle(Handle::new(VmObject::new_paged(1), Rights::DEFAULT_VMO))
            .unwrap();
        let debuglog = system("debuglog", 12);
        let sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        assert_eq!(
            sc.sys_vmo_replace_as_executable(vmo, debuglog, out.into()),
            Err(ZxError::OUT_OF_RANGE),
            "the debuglog resource was taken for the VMEX one"
        );
        assert_eq!(
            unsafe { (out as *const u32).read() },
            0xdead_beef,
            "a refused call wrote a handle out"
        );
        let (_, rights) = ct
            .proc()
            .get_object_and_rights::<VmObject>(vmo)
            .expect("a refused call took the caller's VMO handle away");
        assert!(!rights.contains(Rights::EXECUTE));

        // And the resource it does take: the same call with VMEX succeeds.
        let vmex = system("vmex", 1);
        assert_eq!(
            sc.sys_vmo_replace_as_executable(vmo, vmex, out.into()),
            Ok(())
        );
        let new = unsafe { (out as *const u32).read() };
        let (_, rights) = ct
            .proc()
            .get_object_and_rights::<VmObject>(new)
            .expect("the executable handle is not there");
        assert!(rights.contains(Rights::EXECUTE));
        assert!(
            ct.proc().get_object::<VmObject>(vmo).is_err(),
            "the replaced handle is still valid"
        );
        Box::pin(async move { drop(ct) })
    });
}

#[test]
fn call_limits_apply_to_both_abis_and_iovecs() {
    with_test_thread(|ct| {
        let base = map_user_memory(&ct);
        for syscall in [4, 6] {
            for (options, bytes, handles) in [(0, 65537, 0), (0, 4, 65), (2, 1, 65)] {
                let (a, b) = Channel::create();
                let channel = ct
                    .proc()
                    .add_handle(Handle::new(a, Rights::DEFAULT_CHANNEL))
                    .unwrap();
                let mut moved = Vec::new();
                for i in 0..handles as usize {
                    let h = ct
                        .proc()
                        .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
                        .unwrap();
                    moved.push(h);
                    unsafe {
                        if syscall == 4 {
                            ((base + 1024 + i * 20) as *mut [u32; 5]).write([
                                0,
                                h,
                                0,
                                Rights::SAME_RIGHTS.bits(),
                                0,
                            ]);
                        } else {
                            ((base + 1024 + i * 4) as *mut u32).write(h);
                        }
                    }
                }
                unsafe {
                    (base as *mut ChannelCallArgs).write(ChannelCallArgs {
                        wr_bytes: base + 4096,
                        wr_handles: base + 1024,
                        rd_bytes: base + 512,
                        rd_handles: 0,
                        wr_num_bytes: bytes,
                        wr_num_handles: handles,
                        rd_num_bytes: 4,
                        rd_num_handles: 0,
                    });
                    if options == 2 {
                        ((base + 4096) as *mut [usize; 2]).write([base + 8192, 4]);
                    }
                }
                let mut sc = Syscall {
                    thread: &ct,
                    thread_fn: finish_thread,
                };
                let mut f = Box::pin(sc.syscall(
                    syscall,
                    [
                        channel as usize,
                        options,
                        i64::MAX as usize,
                        base,
                        base + 128,
                        base + 132,
                        0,
                        0,
                    ],
                ));
                assert_eq!(
                    f.as_mut().poll(&mut Context::from_waker(Waker::noop())),
                    Poll::Ready(ZxError::OUT_OF_RANGE as isize)
                );
                assert!(b.read().is_err());
                for h in moved {
                    assert!(ct.proc().get_object::<Event>(h).is_err());
                }
            }
        }
        Box::pin(async move { drop(ct) })
    });
}

#[test]
fn failure_consumes_all_moves_but_preserves_duplicates() {
    with_test_thread(|ct| {
        let base = map_user_memory(&ct);
        let (a, b) = Channel::create();
        let channel = ct
            .proc()
            .add_handle(Handle::new(a, Rights::DEFAULT_CHANNEL))
            .unwrap();
        let moved = ct
            .proc()
            .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
            .unwrap();
        let duplicate = ct
            .proc()
            .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
            .unwrap();
        let later_move = ct
            .proc()
            .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
            .unwrap();
        unsafe {
            (base as *mut ChannelCallArgs).write(ChannelCallArgs {
                wr_bytes: base + 4096,
                wr_handles: base + 256,
                rd_bytes: base + 512,
                rd_handles: 0,
                wr_num_bytes: 4,
                wr_num_handles: 3,
                rd_num_bytes: 4,
                rd_num_handles: 0,
            });
            ((base + 256) as *mut [[u32; 5]; 3]).write([
                [0, moved, u32::MAX, Rights::SAME_RIGHTS.bits(), 0],
                [1, duplicate, u32::MAX, Rights::SAME_RIGHTS.bits(), 0],
                [0, later_move, 0, Rights::SAME_RIGHTS.bits(), 0],
            ]);
        }
        let mut sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        assert_eq!(
            poll_call(&mut sc, channel, base),
            Poll::Ready(ZxError::WRONG_TYPE as isize)
        );
        assert!(ct.proc().get_object::<Event>(moved).is_err());
        assert!(ct.proc().get_object::<Event>(later_move).is_err());
        assert!(ct.proc().get_object::<Event>(duplicate).is_ok());
        assert!(b.read().is_err());
        unsafe {
            let result = ((base + 256) as *const [[u32; 5]; 3]).read();
            assert_eq!(result[0][4] as i32, ZxError::WRONG_TYPE as i32);
            assert_eq!(result[1][4] as i32, ZxError::WRONG_TYPE as i32);
            assert_eq!(result[2][4], 0);
        }
        Box::pin(async move { drop(ct) })
    });
}

#[test]
fn info_versions_preserve_short_buffer_counts_and_boundaries() {
    with_test_thread(|ct| {
        let base = map_user_memory(&ct);
        let vmo = ct
            .proc()
            .add_handle(Handle::new(VmObject::new_paged(1), Rights::DEFAULT_VMO))
            .unwrap();
        let sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        for (topic, size) in [
            (23, 104),
            (0x1000_0017, 120),
            (0x2000_0017, 128),
            (
                0x3000_0017,
                core::mem::size_of::<zircon_object::vm::VmoInfo>(),
            ),
        ] {
            let actual = base + 512;
            let avail = base + 520;
            unsafe {
                core::ptr::write_bytes(base as *mut u8, 0xa5, 1024);
            }
            assert_eq!(
                sc.sys_object_get_info(vmo, topic, base, size - 1, actual.into(), avail.into()),
                Err(ZxError::BUFFER_TOO_SMALL)
            );
            unsafe {
                assert_eq!((actual as *const usize).read(), 0);
                assert_eq!((avail as *const usize).read(), 1);
                assert_eq!((base as *const u8).read(), 0xa5);
            }
            sc.sys_object_get_info(vmo, topic, base, size, actual.into(), avail.into())
                .unwrap();
            unsafe {
                assert_eq!((actual as *const usize).read(), 1);
                assert_eq!((avail as *const usize).read(), 1);
                assert_eq!(((base + size) as *const u8).read(), 0xa5);
            }
            sc.sys_object_get_info(vmo, topic, base, size, 0.into(), 0.into())
                .unwrap();
        }
        Box::pin(async move { drop(ct) })
    });
}

/// `zx_stream_writev` answers the bytes it wrote when the VMO fills part-way
/// through the vector: a 4096-byte VMO takes 3000 + 1096 of three iovecs and
/// says 4096. It used to answer `OUT_OF_RANGE` for the call, once the iovec
/// after the one that filled it was refused, so the caller was told nothing
/// went in and sent the head of its data again. Only a write with no room at
/// all is an error.
#[test]
fn stream_writev_answers_what_it_wrote_when_the_vmo_fills_mid_vector() {
    use zircon_object::vm::{Stream, StreamOptions};
    with_test_thread(|ct| {
        let base = map_user_memory(&ct);
        let vmo = VmObject::new_paged(1);
        vmo.set_content_size(0).unwrap();
        let stream = ct
            .proc()
            .add_handle(Handle::new(
                Stream::create(vmo.clone(), 0, StreamOptions::MODE_WRITE.bits()),
                Rights::DEFAULT_STREAM | Rights::WRITE,
            ))
            .unwrap();
        let (a, b, c) = (base + 8192, base + 12288, base + 16384);
        unsafe {
            core::ptr::write_bytes(a as *mut u8, b'a', 3000);
            core::ptr::write_bytes(b as *mut u8, b'b', 3000);
            core::ptr::write_bytes(c as *mut u8, b'c', 10);
            (base as *mut [[usize; 2]; 3]).write([[a, 3000], [b, 3000], [c, 10]]);
        }
        let actual = base + 256;
        let sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        sc.sys_stream_writev(stream, 0, base.into(), 3, actual.into())
            .unwrap();
        let mut content = [0u8; PAGE_SIZE];
        vmo.read(0, &mut content).unwrap();
        unsafe {
            assert_eq!((actual as *const usize).read(), PAGE_SIZE);
        }
        assert!(content[..3000].iter().all(|&byte| byte == b'a'));
        assert!(content[3000..].iter().all(|&byte| byte == b'b'));
        // The seek is at the end now: a write with no room at all is refused.
        unsafe {
            (base as *mut [[usize; 2]; 1]).write([[c, 10]]);
        }
        assert_eq!(
            sc.sys_stream_writev(stream, 0, base.into(), 1, actual.into()),
            Err(ZxError::OUT_OF_RANGE)
        );
        // The same by offset: two iovecs from 2000 fill the page and say so.
        unsafe {
            (base as *mut [[usize; 2]; 2]).write([[c, 10], [b, 3000]]);
        }
        sc.sys_stream_writev_at(stream, 0, 2000, base.into(), 2, actual.into())
            .unwrap();
        unsafe {
            assert_eq!((actual as *const usize).read(), PAGE_SIZE - 2000);
        }
        vmo.read(0, &mut content).unwrap();
        assert!(content[2000..2010].iter().all(|&byte| byte == b'c'));
        assert!(content[2010..].iter().all(|&byte| byte == b'b'));
        assert_eq!(
            sc.sys_stream_writev_at(stream, 0, PAGE_SIZE, base.into(), 2, actual.into()),
            Err(ZxError::OUT_OF_RANGE)
        );
        Box::pin(async move { drop(ct) })
    });
}

/// `zx_stream_readv_at` from an offset near the top of the address space,
/// through the syscall. The stream answers 0 bytes at any offset past its
/// content, so the scatter ends at the first buffer, and nothing is read or
/// wrapped (`scatter_offset` in `src/stream.rs` is the check for the sum).
#[test]
fn stream_readv_at_from_the_top_of_the_address_space_reads_nothing() {
    use zircon_object::vm::{Stream, StreamOptions};
    with_test_thread(|ct| {
        let base = map_user_memory(&ct);
        let vmo = VmObject::new_paged(1);
        vmo.write(0, &[b'x'; 64]).unwrap();
        let stream = ct
            .proc()
            .add_handle(Handle::new(
                Stream::create(vmo, 0, StreamOptions::MODE_READ.bits()),
                Rights::DEFAULT_STREAM | Rights::READ,
            ))
            .unwrap();
        let (a, b) = (base + 8192, base + 12288);
        unsafe {
            core::ptr::write_bytes(a as *mut u8, 0, 8);
            core::ptr::write_bytes(b as *mut u8, 0, 8);
            (base as *mut [[usize; 2]; 2]).write([[a, 8], [b, 8]]);
        }
        let actual = base + 256;
        unsafe { (actual as *mut usize).write(usize::MAX) };
        let sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        assert_eq!(
            sc.sys_stream_readv_at(stream, 0, usize::MAX - 4, base.into(), 2, actual.into()),
            Ok(())
        );
        unsafe {
            assert_eq!((actual as *const usize).read(), 0);
            assert_eq!((a as *const [u8; 8]).read(), [0; 8]);
            assert_eq!((b as *const [u8; 8]).read(), [0; 8]);
        }
        Box::pin(async move { drop(ct) })
    });
}

/// `zx_stream_create` gives the stream rights by its mode bits and nothing
/// else: no mode, or append alone, is a stream with the default rights and
/// neither READ nor WRITE (`StreamTestCase.Create`).
#[test]
fn stream_create_rights_follow_the_mode_bits_and_no_mode_is_a_stream_too() {
    use zircon_object::vm::{Stream, StreamOptions};
    with_test_thread(|ct| {
        let base = map_user_memory(&ct);
        let out = base + 64;
        let vmo = ct
            .proc()
            .add_handle(Handle::new(VmObject::new_paged(1), Rights::DEFAULT_VMO))
            .unwrap();
        let sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        for (mode, want) in [
            (StreamOptions::empty(), Rights::DEFAULT_STREAM),
            (StreamOptions::MODE_APPEND, Rights::DEFAULT_STREAM),
            (
                StreamOptions::MODE_READ,
                Rights::DEFAULT_STREAM | Rights::READ,
            ),
            (
                StreamOptions::MODE_WRITE,
                Rights::DEFAULT_STREAM | Rights::WRITE,
            ),
            (
                StreamOptions::MODE_READ | StreamOptions::MODE_WRITE,
                Rights::DEFAULT_STREAM | Rights::READ | Rights::WRITE,
            ),
        ] {
            assert_eq!(
                sc.sys_stream_create(mode.bits(), vmo, 0, out.into()),
                Ok(()),
                "{:?}",
                mode
            );
            let handle = unsafe { (out as *const u32).read() };
            let (_, rights) = ct
                .proc()
                .get_object_and_rights::<Stream>(handle)
                .expect("no stream was installed");
            assert_eq!(rights, want, "{:?}", mode);
        }
        assert!(!Rights::DEFAULT_STREAM.intersects(Rights::READ | Rights::WRITE));
        Box::pin(async move { drop(ct) })
    });
}

/// `zx_clock_create` with v0 arguments takes no args struct, so a non-null
/// `args` is `ZX_ERR_INVALID_ARGS` and no clock is made; a null one makes it.
#[test]
fn clock_create_v0_rejects_a_non_null_args_pointer() {
    use zircon_object::object::Clock;
    with_test_thread(|ct| {
        let base = map_user_memory(&ct);
        let out = base + 64;
        unsafe { (out as *mut u32).write(0xdead_beef) };
        let sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        // Options 0: version 0, no flags.
        assert_eq!(
            sc.sys_clock_create(0, (base + 128).into(), out.into()),
            Err(ZxError::INVALID_ARGS)
        );
        assert_eq!(
            unsafe { (out as *const u32).read() },
            0xdead_beef,
            "a refused create wrote a handle out"
        );
        assert_eq!(sc.sys_clock_create(0, 0usize.into(), out.into()), Ok(()));
        let handle = unsafe { (out as *const u32).read() };
        assert!(ct.proc().get_object::<Clock>(handle).is_ok());
        Box::pin(async move { drop(ct) })
    });
}

/// A cache operation over a VMO of 64 GiB with one page committed is one
/// page's work, not sixteen million lookups: `VmoTestCase.CacheOpLargeVmo`
/// ran out of time when every page of the range was looked at in turn.
#[test]
fn a_cache_operation_visits_only_the_committed_pages() {
    with_test_thread(|ct| {
        let sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        const PAGES: usize = 1 << 24;
        let object = VmObject::new_paged(PAGES);
        object.commit(PAGES / 2 * PAGE_SIZE, PAGE_SIZE).unwrap();
        let vmo = ct
            .proc()
            .add_handle(Handle::new(object, Rights::DEFAULT_VMO))
            .unwrap();
        const CACHE_CLEAN_INVALIDATE: u32 = 9;
        let since = std::time::Instant::now();
        for _ in 0..4 {
            sc.sys_vmo_op_range(
                vmo,
                CACHE_CLEAN_INVALIDATE,
                0,
                PAGES * PAGE_SIZE,
                0.into(),
                0,
            )
            .unwrap();
        }
        assert!(
            since.elapsed() < std::time::Duration::from_millis(200),
            "four cache operations over 64 GiB took {:?}",
            since.elapsed()
        );
        Box::pin(async move { drop(ct) })
    });
}

/// Four things userspace could ask for and get a kernel panic, or an `OK`
/// with nothing behind it, instead of an error: a cache operation or a lock
/// in `zx_vmo_op_range` (`unimplemented!()`), an option `zx_job_set_critical`
/// did not know (`unimplemented!()`), a `zx_thread_read_state` with a
/// buffer size the heap cannot hold (the kernel allocated it whole), and a
/// `zx_task_suspend_token` on a job, a bad handle or a thread without the
/// write right (`OK`, with no token written).
#[test]
fn syscalls_that_used_to_panic_or_answer_ok_for_nothing_answer_errors() {
    with_test_thread(|ct| {
        let base = map_user_memory(&ct);
        let sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        let vmo = ct
            .proc()
            .add_handle(Handle::new(VmObject::new_paged(2), Rights::DEFAULT_VMO))
            .unwrap();
        const CACHE_SYNC: u32 = 6;
        const CACHE_INVALIDATE: u32 = 7;
        const LOCK: u32 = 3;
        sc.sys_vmo_op_range(vmo, CACHE_SYNC, 0, 2 * PAGE_SIZE, 0.into(), 0)
            .unwrap();
        sc.sys_vmo_op_range(vmo, CACHE_INVALIDATE, PAGE_SIZE, PAGE_SIZE, 0.into(), 0)
            .unwrap();
        assert_eq!(
            sc.sys_vmo_op_range(vmo, CACHE_SYNC, PAGE_SIZE, 2 * PAGE_SIZE, 0.into(), 0),
            Err(ZxError::OUT_OF_RANGE)
        );
        assert_eq!(
            sc.sys_vmo_op_range(vmo, CACHE_SYNC, usize::MAX, 2, 0.into(), 0),
            Err(ZxError::OUT_OF_RANGE)
        );
        assert_eq!(
            sc.sys_vmo_op_range(vmo, LOCK, 0, PAGE_SIZE, 0.into(), 0),
            Err(ZxError::NOT_SUPPORTED)
        );

        let job = ct
            .proc()
            .add_handle(Handle::new(Job::root(), Rights::DEFAULT_JOB))
            .unwrap();
        let process = ct
            .proc()
            .add_handle(Handle::new(ct.proc().clone(), Rights::DEFAULT_PROCESS))
            .unwrap();
        assert_eq!(
            sc.sys_job_set_critical(job, 2, process),
            Err(ZxError::INVALID_ARGS)
        );

        let other = Thread::create(ct.proc(), "never-started").unwrap();
        let thread = ct
            .proc()
            .add_handle(Handle::new(other.clone(), Rights::DEFAULT_THREAD))
            .unwrap();
        assert_eq!(
            sc.sys_thread_read_state(thread, 0, base.into(), usize::MAX / 2),
            Err(ZxError::BAD_STATE),
            "a thread that never ran has no state to read, and the size is no panic"
        );

        let token = base + 64;
        unsafe { (token as *mut u32).write(0xdead_beef) };
        assert_eq!(
            sc.sys_task_suspend_token(job, token.into()),
            Err(ZxError::WRONG_TYPE)
        );
        assert_eq!(
            sc.sys_task_suspend_token(process, token.into()),
            Err(ZxError::NOT_SUPPORTED)
        );
        assert_eq!(
            sc.sys_task_suspend_token(0x7777_7777, token.into()),
            Err(ZxError::BAD_HANDLE)
        );
        let read_only = ct
            .proc()
            .add_handle(Handle::new(other, Rights::READ))
            .unwrap();
        assert_eq!(
            sc.sys_task_suspend_token(read_only, token.into()),
            Err(ZxError::ACCESS_DENIED)
        );
        unsafe {
            assert_eq!(
                (token as *const u32).read(),
                0xdead_beef,
                "no token was written"
            );
        }
        sc.sys_task_suspend_token(thread, token.into()).unwrap();
        unsafe {
            assert_ne!(
                (token as *const u32).read(),
                0xdead_beef,
                "a thread gets its token"
            );
        }
        Box::pin(async move { drop(ct) })
    });
}

/// `zx_futex_wait` and `zx_futex_requeue` read the futex word to compare it
/// with `current_value`; only null and alignment were checked, so any other
/// address (unmapped, or the kernel's own) was read as the kernel: a fault
/// with no fixup behind it. `zx_futex_requeue` did not check its requeue
/// word at all, and `zx_iommu_create` with a type other than the dummy one
/// was `unimplemented!()`, a kernel panic for whoever holds the root
/// resource.
#[test]
fn futex_words_are_validated_and_iommu_create_refuses_other_types() {
    with_test_thread(|ct| {
        let base = map_user_memory(&ct);
        let mut sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        const FUTEX_WAIT: u32 = 40;
        const INVALID_HANDLE: usize = 0;
        let unmapped = base + 20 * PAGE_SIZE;
        let mut wait = |word: usize, current: i32| {
            let mut f = Box::pin(sc.syscall(
                FUTEX_WAIT,
                [
                    word,
                    current as u32 as usize,
                    INVALID_HANDLE,
                    i64::MAX as usize,
                    0,
                    0,
                    0,
                    0,
                ],
            ));
            f.as_mut().poll(&mut Context::from_waker(Waker::noop()))
        };
        assert_eq!(
            wait(unmapped, 0),
            Poll::Ready(ZxError::INVALID_ARGS as isize),
            "an unmapped word is an error, not a kernel fault"
        );
        assert_eq!(
            wait(0, 0),
            Poll::Ready(ZxError::INVALID_ARGS as isize),
            "the null word"
        );
        assert_eq!(
            wait(base + 2, 0),
            Poll::Ready(ZxError::INVALID_ARGS as isize),
            "a misaligned word"
        );
        unsafe { (base as *mut i32).write(7) };
        assert_eq!(
            wait(base, 8),
            Poll::Ready(ZxError::BAD_STATE as isize),
            "a mapped word is read and compared"
        );

        let requeue = |wake: usize, requeue: usize| {
            sc.sys_futex_requeue(wake.into(), 1, 7, requeue.into(), 1, INVALID_HANDLE as u32)
        };
        assert_eq!(requeue(unmapped, base + 4), Err(ZxError::INVALID_ARGS));
        assert_eq!(requeue(base, 0), Err(ZxError::INVALID_ARGS));
        assert_eq!(requeue(base, base + 6), Err(ZxError::INVALID_ARGS));
        assert_eq!(requeue(base, base), Err(ZxError::INVALID_ARGS));
        requeue(base, base + 4).unwrap();

        let root = ct
            .proc()
            .add_handle(Handle::new(
                Resource::create("root", ResourceKind::ROOT, 0, 0, ResourceFlags::empty()),
                Rights::DEFAULT_RESOURCE,
            ))
            .unwrap();
        let out = base + 64;
        assert_eq!(
            sc.sys_iommu_create(root, 1, base.into(), 1, out.into()),
            Err(ZxError::NOT_SUPPORTED)
        );
        sc.sys_iommu_create(root, 0, base.into(), 1, out.into())
            .unwrap();

        // The vDSO's combined `futex_wake_handle_close_thread_exit` stored
        // `new_value` through `as_ref()` on whatever word it was given: a
        // write to any address, as the kernel. A bad word now skips the
        // store and the thread still exits.
        const FUTEX_WAKE_HANDLE_CLOSE_THREAD_EXIT: u32 = 1005;
        let mut exit_storing = |word: usize, new_value: usize| {
            let mut f = Box::pin(sc.syscall(
                FUTEX_WAKE_HANDLE_CLOSE_THREAD_EXIT,
                [word, 1, new_value, INVALID_HANDLE, 0, 0, 0, 0],
            ));
            f.as_mut().poll(&mut Context::from_waker(Waker::noop()))
        };
        unsafe { (base as *mut i32).write(7) };
        assert_eq!(
            exit_storing(unmapped, 42),
            Poll::Ready(0),
            "no store, no fault"
        );
        assert_eq!(
            exit_storing(base + 2, 42),
            Poll::Ready(0),
            "misaligned: no store"
        );
        assert_eq!(unsafe { (base as *const i32).read() }, 7);
        assert_eq!(exit_storing(base, 42), Poll::Ready(0));
        assert_eq!(
            unsafe { (base as *const i32).read() },
            42,
            "a mapped word is stored"
        );
        Box::pin(async move { drop(ct) })
    });
}

/// Every `*_create` syscall installed the handle before writing the out
/// pointer, so a bad pointer answered `INVALID_ARGS` with the handle (and
/// its object) left in the table where the caller could never reach it. The
/// `replace` syscalls were worse: the old handle was already gone.
#[test]
fn a_bad_out_pointer_leaves_no_handle_behind() {
    with_test_thread(|ct| {
        let base = map_user_memory(&ct);
        let sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        let proc = ct.proc();
        let unmapped = base + 20 * PAGE_SIZE;
        let good = base;
        let read_out = || unsafe { (good as *const u32).read() };
        let installed = |value: u32| proc.get_handle_info(value).is_ok();

        sc.sys_event_create(0, good.into()).unwrap();
        let first = read_out();
        for bad in [unmapped, 0, base + 2] {
            assert_eq!(
                sc.sys_event_create(0, bad.into()),
                Err(ZxError::INVALID_ARGS)
            );
            assert!(
                !installed(first + 4),
                "the event of the failed create ({:#x}) stays out of the table",
                bad
            );
        }
        sc.sys_event_create(0, good.into()).unwrap();
        assert_eq!(read_out(), first + 4, "no handle value was consumed");
        let next = first + 8;

        // Pairs: neither handle stays, and the good pointer is not written.
        unsafe { (good as *mut u32).write(0xdead_beef) };
        assert_eq!(
            sc.sys_channel_create(0, good.into(), unmapped.into()),
            Err(ZxError::INVALID_ARGS)
        );
        assert_eq!(
            sc.sys_channel_create(0, unmapped.into(), good.into()),
            Err(ZxError::INVALID_ARGS)
        );
        assert_eq!(read_out(), 0xdead_beef, "the good half is not written");
        assert!(!installed(next) && !installed(next + 4));

        // A duplicate that cannot be handed over is closed again.
        let rights = Rights::DEFAULT_EVENT.bits();
        assert_eq!(
            sc.sys_handle_duplicate(first, rights, unmapped.into()),
            Err(ZxError::INVALID_ARGS)
        );
        assert!(!installed(next));

        // A replace that cannot be handed over keeps the old handle.
        assert_eq!(
            sc.sys_handle_replace(first, rights, unmapped.into()),
            Err(ZxError::INVALID_ARGS)
        );
        assert!(installed(first), "the caller keeps its event");
        assert!(!installed(next));

        // vmar_allocate looks at both out pointers before allocating.
        let vmar = proc
            .add_handle(Handle::new(
                proc.vmar(),
                Rights::DEFAULT_VMAR | Rights::READ | Rights::WRITE,
            ))
            .unwrap();
        // The duplicate and the replace above took a value each before being
        // closed again, so the next value is whatever the table says now.
        let next = vmar + 4;
        const CAN_MAP_READ: u32 = 1 << 7;
        const CAN_MAP_WRITE: u32 = 1 << 8;
        let options = CAN_MAP_READ | CAN_MAP_WRITE;
        for (out_vmar, out_addr) in [(unmapped, good + 8), (good, unmapped)] {
            assert_eq!(
                sc.sys_vmar_allocate(
                    vmar,
                    options,
                    0,
                    PAGE_SIZE as u64,
                    out_vmar.into(),
                    out_addr.into()
                ),
                Err(ZxError::INVALID_ARGS)
            );
            assert!(!installed(next), "no child vmar handle");
        }
        sc.sys_vmar_allocate(
            vmar,
            options,
            0,
            PAGE_SIZE as u64,
            good.into(),
            (good + 8).into(),
        )
        .unwrap();
        assert_eq!(
            read_out(),
            next,
            "the failed allocations left no child behind"
        );
        Box::pin(async move { drop(ct) })
    });
}

/// `ZX_JOB_POL_BASIC_V2` entries are twelve bytes (condition, action, flags)
/// and were read as v1's eight, so from the second entry on the kernel took
/// each `flags` for the next condition. The SDK has sent v2 since 2020.
#[test]
fn job_set_policy_reads_v2_entries_at_their_own_size() {
    use zircon_object::task::{PolicyAction, PolicyCondition};
    with_test_thread(|ct| {
        let base = map_user_memory(&ct);
        let sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        let proc = ct.proc();
        let job = Job::root().create_child().unwrap();
        let handle = proc
            .add_handle(Handle::new(job.clone(), Rights::DEFAULT_JOB))
            .unwrap();
        const JOB_POL_BASIC_V2: u32 = 0x0100_0000;
        const JOB_POL_RELATIVE: u32 = 0;
        const NEW_VMO: u32 = 4;
        const NEW_CHANNEL: u32 = 5;
        const ALLOW: u32 = 0;
        const DENY: u32 = 1;
        const OVERRIDE_ALLOW: u32 = 0;
        let write = |words: &[u32]| unsafe {
            for (i, w) in words.iter().enumerate() {
                ((base + 4 * i) as *mut u32).write(*w);
            }
        };
        // [NEW_VMO deny, NEW_CHANNEL allow], in v2 layout.
        write(&[
            NEW_VMO,
            DENY,
            OVERRIDE_ALLOW,
            NEW_CHANNEL,
            ALLOW,
            OVERRIDE_ALLOW,
        ]);
        sc.sys_job_set_policy(handle, JOB_POL_RELATIVE, JOB_POL_BASIC_V2, base, 2)
            .unwrap();
        let policy = job.policy();
        assert_eq!(
            policy.get_action(PolicyCondition::NewVMO),
            Some(PolicyAction::Deny)
        );
        assert_eq!(
            policy.get_action(PolicyCondition::NewChannel),
            Some(PolicyAction::Allow)
        );
        assert_eq!(
            policy.get_action(PolicyCondition::BadHandle),
            None,
            "a flags word is not a condition"
        );
        // A flags word that is neither override value is refused.
        let other = Job::root().create_child().unwrap();
        let other_handle = proc
            .add_handle(Handle::new(other.clone(), Rights::DEFAULT_JOB))
            .unwrap();
        write(&[NEW_VMO, DENY, 2]);
        assert_eq!(
            sc.sys_job_set_policy(other_handle, JOB_POL_RELATIVE, JOB_POL_BASIC_V2, base, 1),
            Err(ZxError::INVALID_ARGS)
        );
        assert_eq!(other.policy().get_action(PolicyCondition::NewVMO), None);
        Box::pin(async move { drop(ct) })
    });
}

/// `zx_task_kill` used to answer `WRONG_TYPE` to everything it could not
/// kill: a handle that is not one, and a task handle without the right.
#[test]
fn task_kill_says_why_it_refused() {
    with_test_thread(|ct| {
        let mut sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        let proc = ct.proc();
        assert_eq!(sc.sys_task_kill(0xdead_beef), Err(ZxError::BAD_HANDLE));
        // A job with every right but DESTROY is the right kind of object and
        // not enough rights to it.
        let job = Job::root().create_child().unwrap();
        let read_only = proc
            .add_handle(Handle::new(
                job.clone(),
                Rights::DEFAULT_JOB & !Rights::DESTROY,
            ))
            .unwrap();
        assert_eq!(sc.sys_task_kill(read_only), Err(ZxError::ACCESS_DENIED));
        // A killed job refuses children; a refused kill kills nothing.
        assert!(job.create_child().is_ok());
        // An event with the DESTROY right is the wrong kind of object.
        let event = proc
            .add_handle(Handle::new(Event::new(), Rights::DESTROY))
            .unwrap();
        assert_eq!(sc.sys_task_kill(event), Err(ZxError::WRONG_TYPE));
        // And with the right, the job dies.
        let full = proc
            .add_handle(Handle::new(job.clone(), Rights::DEFAULT_JOB))
            .unwrap();
        assert_eq!(sc.sys_task_kill(full), Ok(()));
        assert_eq!(job.create_child().err(), Some(ZxError::BAD_STATE));
        Box::pin(async move { drop(ct) })
    });
}

/// `zx_process_read_memory` copies through a kernel buffer of at most 64 KiB
/// now, however much is asked for; a read longer than that has to come out
/// whole and in order.
#[test]
fn process_read_memory_reads_past_one_kernel_buffer_in_order() {
    with_test_thread(|ct| {
        let src = map_user_memory(&ct);
        let dst = map_user_memory(&ct);
        let sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        let proc = ct.proc();
        let len = 20 * PAGE_SIZE;
        assert!(len > 64 * 1024, "the read has to span two chunks");
        for i in 0..len {
            unsafe { ((src + i) as *mut u8).write((i % 251) as u8) };
        }
        let handle = proc
            .add_handle(Handle::new(proc.clone(), Rights::DEFAULT_PROCESS))
            .unwrap();
        // `actual` lives in the destination window's last word; the read is
        // one word shorter so the two never overlap.
        let actual = dst + len - 8;
        let want = len - 8;
        sc.sys_process_read_memory(handle, src, dst.into(), want, actual.into())
            .unwrap();
        assert_eq!(unsafe { (actual as *const usize).read() }, want);
        for i in (0..want).step_by(4093) {
            assert_eq!(
                unsafe { ((dst + i) as *const u8).read() },
                (i % 251) as u8,
                "byte {} of the copy",
                i
            );
        }
        // Past the end of the mapping the read is short, not an error.
        let tail = 3 * PAGE_SIZE;
        sc.sys_process_read_memory(handle, src + len - tail, dst.into(), want, actual.into())
            .unwrap();
        assert_eq!(unsafe { (actual as *const usize).read() }, tail);
        Box::pin(async move { drop(ct) })
    });
}

/// `zx_thread_raise_exception` existed only as a syscall number: it answered
/// `NOT_SUPPORTED` for everything, which hung `UserExceptionsTest.Delivered`
/// in the core suite -- the test's main thread waits on the exception channel
/// for an exception the call could never raise, so the whole run sat there
/// until the 90 s timeout killed it.
///
/// These are the three rejections, all `INVALID_ARGS`, each against a request
/// that is otherwise valid so a blanket rejection cannot pass: the job
/// debugger is the only target, `ZX_EXCP_USER` the only type, and the context
/// is not optional. Nobody listening is **not** one of them, and that half is
/// covered where the exception itself lives, by
/// `zircon_object`'s `a_user_exception_nobody_listens_to_leaves_the_process_alone`:
/// it cannot be asserted from one poll here, because the successful path
/// parks the thread in `BlockedException` and comes back `Pending`.
///
/// It goes through `Syscall::syscall` rather than calling the method, so the
/// number the dispatcher routes on is part of what is tested: the whole bug
/// was a number with nothing behind it.
#[test]
fn raising_a_user_exception_rejects_only_what_zircon_rejects() {
    const RAISE_EXCEPTION: u32 = 167;
    const JOB_DEBUGGER: usize = 1;
    const EXCP_USER: usize = 0x309 | 0x8000;
    const FATAL_PAGE_FAULT: usize = 0x108;

    with_test_thread(|ct| {
        let mut sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        let context = map_user_memory(&ct);
        let mut raise = |target: usize, type_: usize, ctx: usize| {
            let mut f = Box::pin(sc.syscall(RAISE_EXCEPTION, [target, type_, ctx, 0, 0, 0, 0, 0]));
            f.as_mut().poll(&mut Context::from_waker(Waker::noop()))
        };
        let rejected = Poll::Ready(ZxError::INVALID_ARGS as isize);
        assert_eq!(
            raise(0, EXCP_USER, context),
            rejected,
            "target 0 is not the job debugger"
        );
        assert_eq!(
            raise(JOB_DEBUGGER, FATAL_PAGE_FAULT, context),
            rejected,
            "a fault type is not ZX_EXCP_USER"
        );
        // The null context. This one case cannot be pinned by mutation from
        // here: dropping the explicit null check leaves the behaviour
        // unchanged, because address 0 is not mapped in this process either,
        // so `validate_user_range` rejects it anyway. The check is kept
        // regardless -- Zircon requires a non-null context whether or not the
        // caller happens to have page zero mapped, and mapping page zero to
        // tell the two apart is its own hazard.
        assert_eq!(
            raise(JOB_DEBUGGER, EXCP_USER, 0),
            rejected,
            "the context is not optional"
        );
        // Unmapped, but not null: the two words are read out of the caller's
        // own space or not at all, and the check that says so is not the null
        // one.
        assert_eq!(
            raise(JOB_DEBUGGER, EXCP_USER, context + 0x4000_0000),
            rejected,
            "a context outside the caller's mappings"
        );
        Box::pin(async move { drop(ct) })
    });
}

/// Handle / type errors must win over options, kind, buffer, and rights-bits
/// validation. Several syscalls used to answer INVALID_ARGS / ACCESS_DENIED
/// for a bad or wrong-typed handle when the caller also passed a bad argument.
#[test]
fn handle_errors_are_not_masked_by_bad_options_or_args() {
    use zircon_object::signal::EventPair;
    // No user mapping: every path below fails before writing an out pointer.
    with_test_thread(|ct| {
        let sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        let proc = ct.proc();
        let bad = 0x7777_7777u32;
        let null = 0usize;
        let event = proc
            .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
            .unwrap();

        // exception_channel: wrong type before options/rights.
        assert_eq!(
            sc.sys_create_exception_channel(event, 2, null.into()),
            Err(ZxError::WRONG_TYPE)
        );
        assert_eq!(
            sc.sys_create_exception_channel(bad, 0, null.into()),
            Err(ZxError::BAD_HANDLE)
        );

        // get_child: WRONG_TYPE before missing ENUMERATE / bad rights bits.
        assert_eq!(
            sc.sys_object_get_child(event, 0, !0, null.into()),
            Err(ZxError::WRONG_TYPE)
        );

        // vmar_allocate / map: BAD_HANDLE before unknown option bits.
        const UNKNOWN_OPT: u32 = 1 << 13;
        assert_eq!(
            sc.sys_vmar_allocate(
                bad,
                UNKNOWN_OPT,
                0,
                PAGE_SIZE as u64,
                null.into(),
                null.into()
            ),
            Err(ZxError::BAD_HANDLE)
        );
        assert_eq!(
            sc.sys_vmar_map(bad, UNKNOWN_OPT, 0, bad, 0, PAGE_SIZE, null.into()),
            Err(ZxError::BAD_HANDLE)
        );
        assert_eq!(
            sc.sys_vmar_map_clock(bad, UNKNOWN_OPT, 0, bad, 0, null.into()),
            Err(ZxError::BAD_HANDLE)
        );

        // job_set_critical: BAD_HANDLE before options!=0/1.
        assert_eq!(
            sc.sys_job_set_critical(bad, 2, bad),
            Err(ZxError::BAD_HANDLE)
        );

        // thread_*_state: BAD_HANDLE before a bad kind.
        assert_eq!(
            sc.sys_thread_read_state(bad, u32::MAX, null.into(), 8),
            Err(ZxError::BAD_HANDLE)
        );
        assert_eq!(
            sc.sys_thread_write_state(bad, u32::MAX, null.into(), 8),
            Err(ZxError::BAD_HANDLE)
        );

        // process_*_memory: BAD_HANDLE / WRONG_TYPE before a null buffer.
        assert_eq!(
            sc.sys_process_read_memory(bad, 0, null.into(), 0, null.into()),
            Err(ZxError::BAD_HANDLE)
        );
        assert_eq!(
            sc.sys_process_write_memory(event, 0, null.into(), 0, null.into()),
            Err(ZxError::WRONG_TYPE)
        );

        // signal_peer: the handle is checked first, but a closed peer is not
        // a handle error. Zircon's `PeeredDispatcher::user_signal_peer`
        // rejects masks outside ZX_USER_SIGNAL_ALL with INVALID_ARGS before
        // it takes the lock and looks for the peer, so PEER_CLOSED is only
        // for a valid mask.
        let (a, b) = EventPair::create();
        drop(b);
        let pair = proc
            .add_handle(Handle::new(a, Rights::DEFAULT_EVENTPAIR))
            .unwrap();
        assert_eq!(
            sc.sys_object_signal_peer(pair, !0, !0),
            Err(ZxError::INVALID_ARGS)
        );
        assert_eq!(
            sc.sys_object_signal_peer(pair, 0, zircon_object::object::Signal::USER_SIGNAL_0.bits()),
            Err(ZxError::PEER_CLOSED)
        );
        Box::pin(async move { drop(ct) })
    });
}

/// `FutexTest.WaitInvalidOwner`, case by case, plus the one owner Zircon
/// allows that looks like it should not be.
///
/// Every case the suite asks about carries `ZX_TIME_INFINITE`, so accepting
/// one is not a wrong error code: it is a thread that never comes back. Two
/// of them were accepted -- an unstarted thread, and the very thread about to
/// block -- and the `zircon-core` suite stopped dead there with 207 cases
/// green behind it. Only the queue rule ("the owner is already waiting on
/// this futex") was enforced, and neither of those two is on the queue at the
/// moment it is checked.
///
/// The last case is the guard against over-rejecting: a thread that has
/// *died* is a legal owner, which is why the predicate is "never started" and
/// not "not running".
#[test]
fn futex_wait_refuses_the_owners_zircon_refuses() {
    with_test_thread(|ct| {
        let base = map_user_memory(&ct);
        unsafe { (base as *mut i32).write(42) };
        let event = ct
            .proc()
            .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
            .unwrap();
        let unstarted = ct
            .proc()
            .add_handle(Handle::new(
                Thread::create(ct.proc(), "unstarted").unwrap(),
                Rights::DEFAULT_THREAD,
            ))
            .unwrap();
        let myself = ct
            .proc()
            .add_handle(Handle::new(ct.inner(), Rights::DEFAULT_THREAD))
            .unwrap();
        // `Thread::start` only marks the thread `Running` and spawns its
        // future, so reading the state straight after it gives `Running`,
        // measured: the executor turns it into `Dead` a few milliseconds
        // later. Without waiting here the last case below would be asking
        // about a *running* owner while claiming to ask about a dead one.
        let departed_thread = Thread::create(ct.proc(), "departed").unwrap();
        departed_thread.start(finish_thread).unwrap();
        for _ in 0..1000 {
            if departed_thread.state() == ThreadState::Dead {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            departed_thread.state(),
            ThreadState::Dead,
            "the owner never died, so the case below would prove nothing"
        );
        let departed = ct
            .proc()
            .add_handle(Handle::new(departed_thread, Rights::DEFAULT_THREAD))
            .unwrap();
        let mut sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        const FUTEX_WAIT: u32 = 40;
        let mut wait = |owner: u32| {
            let mut f = Box::pin(sc.syscall(
                FUTEX_WAIT,
                [base, 42, owner as usize, i64::MAX as usize, 0, 0, 0, 0],
            ));
            f.as_mut().poll(&mut Context::from_waker(Waker::noop()))
        };
        assert_eq!(
            wait(event),
            Poll::Ready(ZxError::WRONG_TYPE as isize),
            "an owner that is not a thread at all"
        );
        assert_eq!(
            wait(unstarted),
            Poll::Ready(ZxError::INVALID_ARGS as isize),
            "a thread that has been created but never started"
        );
        assert_eq!(
            wait(myself),
            Poll::Ready(ZxError::INVALID_ARGS as isize),
            "the very thread that is about to block on the futex"
        );
        assert_eq!(
            wait(departed),
            Poll::Pending,
            "a thread that has died IS a legal owner, so this one waits"
        );

        // The requeue side shares the same owner check, and `FUTEX_WAIT`
        // above does not reach it: without these two the rule could be
        // dropped from `zx_futex_requeue` alone and every assertion here
        // would still pass, with `FutexTest.RequeueInvalidOwner` failing
        // again. `requeue_ptr` only names the other queue, so a second word
        // four bytes along is all it needs.
        let requeue =
            |owner: u32| sc.sys_futex_requeue(base.into(), 1, 42, (base + 4).into(), 1, owner);
        assert_eq!(
            requeue(unstarted),
            Err(ZxError::INVALID_ARGS),
            "a requeue owner that has never started"
        );
        assert_eq!(
            requeue(event),
            Err(ZxError::WRONG_TYPE),
            "a requeue owner that is not a thread"
        );
        assert_eq!(requeue(departed), Ok(()), "a dead requeue owner is legal");
        Box::pin(async move { drop(ct) })
    });
}

/// `zx_handle_duplicate` refuses a handle without `ZX_RIGHT_DUPLICATE` with
/// `ZX_ERR_ACCESS_DENIED`, and rights that are not a subset of the source's
/// with `ZX_ERR_INVALID_ARGS` (the syscall's documented errors; Zircon's
/// `sys_handle_duplicate` checks the right first). The only test of the right
/// was `process.rs`'s `handle_duplicate`, which passes the check in as its own
/// closure: the check `sys_handle_duplicate` makes could be dropped and any
/// handle copied, with every test green.
#[test]
fn a_handle_without_the_duplicate_right_is_not_duplicated() {
    with_test_thread(|ct| {
        let base = map_user_memory(&ct);
        let sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        let proc = ct.proc();
        let out = base;
        let read_out = || unsafe { (out as *const u32).read() };
        let fixed_event = Event::new();
        let fixed_koid = fixed_event.id();
        let fixed = proc
            .add_handle(Handle::new(
                fixed_event,
                Rights::DEFAULT_EVENT - Rights::DUPLICATE,
            ))
            .unwrap();
        let count = || proc.count_handles_to(fixed_koid);
        let handles = count();
        unsafe { (out as *mut u32).write(0xdead_beef) };
        assert_eq!(
            sc.sys_handle_duplicate(fixed, Rights::SAME_RIGHTS.bits(), out.into()),
            Err(ZxError::ACCESS_DENIED),
            "a handle without ZX_RIGHT_DUPLICATE was duplicated"
        );
        assert_eq!(read_out(), 0xdead_beef, "the out pointer was written");
        assert_eq!(count(), handles, "a handle was installed anyway");

        // With the right, asking for one the source does not have.
        let dupable_event = Event::new();
        let dupable_koid = dupable_event.id();
        let dupable = proc
            .add_handle(Handle::new(
                dupable_event,
                Rights::DUPLICATE | Rights::TRANSFER | Rights::WAIT,
            ))
            .unwrap();
        let count = || proc.count_handles_to(dupable_koid);
        let handles = count();
        assert_eq!(
            sc.sys_handle_duplicate(
                dupable,
                (Rights::DUPLICATE | Rights::WRITE).bits(),
                out.into()
            ),
            Err(ZxError::INVALID_ARGS),
            "rights the source does not hold were granted"
        );
        assert_eq!(read_out(), 0xdead_beef, "the out pointer was written");
        assert_eq!(count(), handles, "a handle was installed anyway");

        // And the control: a subset is granted.
        assert_eq!(
            sc.sys_handle_duplicate(dupable, Rights::WAIT.bits(), out.into()),
            Ok(())
        );
        assert_eq!(count(), handles + 1);
        let new = read_out();
        let (_, rights) = proc.get_dyn_object_and_rights(new).unwrap();
        assert_eq!(
            rights,
            Rights::WAIT,
            "the duplicate has the rights asked for"
        );
        Box::pin(async move { drop(ct) })
    });
}

/// `zx_handle_replace` duplicated the handle and then removed the old value
/// in a second hold of the table. A sibling thread closing the old value in
/// between made the call answer `BAD_HANDLE` with the duplicate still
/// installed under a value the caller never learned: a handle nothing could
/// close. Raced here from a second OS thread; every round must end with no
/// handle to the event left but the one the replace answered, if any.
#[test]
fn a_replace_racing_a_close_leaves_no_handle_behind() {
    with_test_thread(|ct| {
        let base = map_user_memory(&ct);
        let sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        let proc = ct.proc().clone();
        // The closer waits for the moment the table holds two handles to the
        // event -- the duplicate is in, the old value not yet out -- and
        // closes the old value right then. An atomic replace never shows
        // two, and the closer gives up once the replace has answered.
        let (to_closer, values) = std::sync::mpsc::channel::<(u32, u64)>();
        let (closed, closes) = std::sync::mpsc::channel::<()>();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let closer = {
            let proc = proc.clone();
            let done = done.clone();
            std::thread::spawn(move || {
                for (value, koid) in values {
                    while !done.load(std::sync::atomic::Ordering::Acquire)
                        && proc.count_handles_to(koid) != 2
                    {
                        std::hint::spin_loop();
                    }
                    let _ = proc.remove_handle(value);
                    closed.send(()).unwrap();
                }
            })
        };
        let rights = Rights::SAME_RIGHTS.bits();
        for _ in 0..20_000 {
            let event = Event::new();
            let koid = event.id();
            let value = proc
                .add_handle(Handle::new(event, Rights::DEFAULT_EVENT))
                .unwrap();
            done.store(false, std::sync::atomic::Ordering::Release);
            to_closer.send((value, koid)).unwrap();
            let replaced = sc.sys_handle_replace(value, rights, base.into());
            done.store(true, std::sync::atomic::Ordering::Release);
            closes.recv().unwrap();
            if replaced.is_ok() {
                let new = unsafe { (base as *const u32).read() };
                proc.remove_handle(new).unwrap();
            }
            assert_eq!(
                proc.count_handles_to(koid),
                0,
                "a replace that lost to a close left a handle nobody can name"
            );
        }
        drop(to_closer);
        closer.join().unwrap();
        Box::pin(async move { drop(ct) })
    });
}

/// `zx_handle_close_many` closes every valid value in the list even when
/// one of them is bad, and answers `BAD_HANDLE` (Zircon's `RemoveHandles`).
/// It used to stop at the bad value and leave the rest open.
#[test]
fn close_many_closes_the_rest_after_a_bad_value() {
    with_test_thread(|ct| {
        let base = map_user_memory(&ct);
        let sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        let proc = ct.proc();
        let a = proc
            .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
            .unwrap();
        let b = proc
            .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
            .unwrap();
        let list = [a, 0, 0xdead_0003u32, b];
        unsafe { core::ptr::copy_nonoverlapping(list.as_ptr(), base as *mut u32, list.len()) };
        assert_eq!(
            sc.sys_handle_close_many(base.into(), list.len()),
            Err(ZxError::BAD_HANDLE)
        );
        assert!(proc.get_handle_info(a).is_err(), "the one before is closed");
        assert!(
            proc.get_handle_info(b).is_err(),
            "the one after the bad value is closed too"
        );
        Box::pin(async move { drop(ct) })
    });
}

/// A handle to the channel endpoint being written, or to its peer, is
/// refused with `NOT_SUPPORTED` whatever its value. The self check compared
/// handle VALUES, so a duplicate of the written endpoint went through, and
/// so did its peer -- whose handle then sat in the peer's own queue, holding
/// the peer and everything on it alive for good once the other end closed.
#[test]
fn a_channel_cannot_carry_its_own_endpoint_or_its_peer() {
    with_test_thread(|ct| {
        let base = map_user_memory(&ct);
        let sc = Syscall {
            thread: &ct,
            thread_fn: finish_thread,
        };
        let proc = ct.proc().clone();
        let (a, b) = Channel::create();
        let (a_koid, b_koid) = (a.id(), b.id());
        let a = proc
            .add_handle(Handle::new(a, Rights::DEFAULT_CHANNEL))
            .unwrap();
        let b_value = proc
            .add_handle(Handle::new(b, Rights::DEFAULT_CHANNEL))
            .unwrap();
        let write_one = |sc: &Syscall<'_>, handle: u32| {
            unsafe { (base as *mut u32).write(handle) };
            let mut f = Box::pin(sc.sys_channel_write(a, 0, base.into(), 0, base.into(), 1));
            match f.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
                Poll::Ready(r) => r,
                Poll::Pending => panic!("a write does not wait"),
            }
        };
        // A second handle to the written endpoint.
        let a_dup = proc
            .dup_handle_operating_rights(a, |rights| Ok(rights))
            .unwrap();
        assert_eq!(write_one(&sc, a_dup), Err(ZxError::NOT_SUPPORTED));
        assert_eq!(
            proc.count_handles_to(a_koid),
            1,
            "the moved handle is consumed"
        );
        // The peer.
        assert_eq!(write_one(&sc, b_value), Err(ZxError::NOT_SUPPORTED));
        assert_eq!(
            proc.count_handles_to(b_koid),
            0,
            "the moved handle is consumed"
        );
        Box::pin(async move { drop(ct) })
    });
}
