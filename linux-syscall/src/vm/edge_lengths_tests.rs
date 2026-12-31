//! Lengths and addresses at the edges of the address space, through the
//! memory syscalls: a length that wraps when it is rounded to a page, an
//! end past the top, a start off a page. Each must be the errno Linux
//! answers (`mm/mmap.c`, `mm/mprotect.c`, `mm/madvise.c`, `mm/mincore.c`,
//! `mm/msync.c`, `mm/mremap.c`), never a panic, and never a change to a
//! mapping the call did not name: the canary page beside them keeps its
//! byte through all of it.
//!
//! Fixed pids live in 63_80x here.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use linux_object::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, ROOT_JOB};

const PAGE: usize = PAGE_SIZE;
const ANON_PRIVATE: usize = 0x22;
const MAP_FIXED: usize = 0x10;
const RW: usize = 0x3;
const MADV_DONTNEED: usize = 4;
const MS_ASYNC: usize = 1;
const MS_SYNC: usize = 4;
const MREMAP_MAYMOVE: usize = 1;
/// Lengths that are not a size at all: rounded up to a page each wraps to
/// 0 or to almost nothing.
const HUGE: [usize; 3] = [usize::MAX, usize::MAX - PAGE + 2, usize::MAX / 2 + 1];

fn a_process(pid: KoID) -> Arc<Process> {
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "edges", LinuxProcess::new(RamFS::new(), 0))
        .unwrap()
}

async fn anon(sys: &Syscall<'_>, addr: usize, len: usize, flags: usize) -> SysResult {
    sys.sys_mmap(
        addr,
        len,
        RW,
        ANON_PRIVATE | flags,
        FileDesc::from(-1i32 as usize),
        0,
    )
    .await
}

/// Where each test's canary goes: an address of its own, by its pid.
///
/// On the host every process's pages are the test binary's own addresses.
/// Picked by `mmap(0, ..)`, the three canaries all landed on the lowest
/// free page, one host page: a test's munmap or mprotect took another's
/// away under it (SIGSEGV for the whole run, about 1 in 25).
fn canary_address(sys: &Syscall<'_>) -> usize {
    0x0063_8000_0000 + (sys.zircon_process().id() as usize - 63_800) * 0x10_0000
}

/// A mapped page with a byte in it, for the calls to leave alone.
async fn a_canary(sys: &Syscall<'_>) -> usize {
    let want = canary_address(sys);
    let at = anon(sys, want, PAGE, MAP_FIXED).await.unwrap();
    assert_eq!(at, want);
    // Under libos no CPU takes the fault a store would: ask the VMAR.
    sys.zircon_process()
        .vmar()
        .handle_page_fault(at, MMUFlags::WRITE | MMUFlags::USER)
        .unwrap();
    UserOutPtr::<u8>::from(at).write(0x5a).unwrap();
    at
}

fn canary_holds(at: usize) -> bool {
    UserInPtr::<u8>::from(at).read() == Ok(0x5a)
}

#[test]
fn mmap_and_munmap_at_the_edges() {
    let proc = a_process(63_800);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let canary = a_canary(sys).await;
            assert_eq!(anon(sys, 0, 0, 0).await, Err(LxError::EINVAL), "len 0");
            for len in HUGE {
                assert_eq!(
                    anon(sys, 0, len, 0).await,
                    Err(LxError::ENOMEM),
                    "len {:#x}",
                    len
                );
            }
            // A fixed range that runs past the top.
            let top = usize::MAX & !(PAGE - 1);
            assert!(
                anon(sys, top, PAGE, MAP_FIXED).await.is_err(),
                "past the top"
            );
            assert_eq!(
                anon(sys, canary + 1, PAGE, MAP_FIXED).await,
                Err(LxError::EINVAL),
                "a fixed address off a page"
            );
            assert_eq!(
                sys.sys_munmap(canary + 1, PAGE),
                Err(LxError::EINVAL),
                "off a page"
            );
            assert_eq!(sys.sys_munmap(canary, 0), Err(LxError::EINVAL), "len 0");
            for len in HUGE {
                assert_eq!(
                    sys.sys_munmap(canary, len),
                    Err(LxError::EINVAL),
                    "len {:#x}",
                    len
                );
            }
            assert!(canary_holds(canary));
        })
    });
}

#[test]
fn mprotect_madvise_mincore_msync_at_the_edges() {
    let proc = a_process(63_801);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let canary = a_canary(sys).await;
            let mut vec = [0u8; 4];
            let vp = vec.as_mut_ptr() as usize;
            let v = || UserOutPtr::<u8>::from(vp);
            // mprotect: off a page EINVAL, an end that wraps or runs past
            // what is mapped ENOMEM, an unknown bit EINVAL, an empty range
            // nothing at all. (Linux changes the mappings before a hole it
            // then reports, so the canary is asked for what it has.)
            assert_eq!(sys.sys_mprotect(canary + 1, PAGE, RW), Err(LxError::EINVAL));
            assert_eq!(sys.sys_mprotect(canary, 0, RW), Ok(0));
            assert_eq!(sys.sys_mprotect(canary, PAGE, 0x100), Err(LxError::EINVAL));
            for len in HUGE {
                assert_eq!(
                    sys.sys_mprotect(canary, len, RW),
                    Err(LxError::ENOMEM),
                    "mprotect len {:#x}",
                    len
                );
            }
            // madvise: a length that wraps when rounded is EINVAL; a start
            // off a page EINVAL; an empty one 0; an unknown advice EINVAL.
            assert_eq!(
                sys.sys_madvise(canary + 1, PAGE, MADV_DONTNEED),
                Err(LxError::EINVAL)
            );
            assert_eq!(sys.sys_madvise(canary, 0, MADV_DONTNEED), Ok(0));
            assert_eq!(sys.sys_madvise(canary, PAGE, 999), Err(LxError::EINVAL));
            assert!(
                sys.sys_madvise(canary, usize::MAX, MADV_DONTNEED).is_err(),
                "madvise len wraps"
            );
            // mincore: off a page EINVAL, past the top ENOMEM.
            assert_eq!(sys.sys_mincore(canary + 1, PAGE, v()), Err(LxError::EINVAL));
            for len in HUGE {
                assert_eq!(
                    sys.sys_mincore(canary, len, v()),
                    Err(LxError::ENOMEM),
                    "mincore len {:#x}",
                    len
                );
            }
            // msync: off a page EINVAL, both sync kinds EINVAL. A length
            // that rounds up to 0 is an empty range, 0 (`if (end == start)
            // goto out` with `error = 0`), and one past what is mapped is
            // ENOMEM.
            assert_eq!(
                sys.sys_msync(canary + 1, PAGE, MS_ASYNC),
                Err(LxError::EINVAL)
            );
            assert_eq!(
                sys.sys_msync(canary, PAGE, MS_ASYNC | MS_SYNC),
                Err(LxError::EINVAL)
            );
            for (len, want) in [
                (HUGE[0], Ok(0)),
                (HUGE[1], Ok(0)),
                (HUGE[2], Err(LxError::ENOMEM)),
            ] {
                assert_eq!(
                    sys.sys_msync(canary, len, MS_ASYNC),
                    want,
                    "msync len {:#x}",
                    len
                );
            }
            assert!(canary_holds(canary), "nothing touched the canary");
        })
    });
}

#[test]
fn mremap_at_the_edges() {
    let proc = a_process(63_802);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let canary = a_canary(sys).await;
            for len in HUGE {
                let got = sys.sys_mremap(canary, PAGE, len, MREMAP_MAYMOVE, 0);
                assert!(got.is_err(), "grow to {:#x}: {:?}", len, got);
                let got = sys.sys_mremap(canary, len, PAGE, MREMAP_MAYMOVE, 0);
                assert!(got.is_err(), "from {:#x}: {:?}", len, got);
            }
            assert_eq!(
                sys.sys_mremap(canary + 1, PAGE, PAGE, MREMAP_MAYMOVE, 0),
                Err(LxError::EINVAL),
                "off a page"
            );
            assert_eq!(
                sys.sys_mremap(canary, PAGE, 0, MREMAP_MAYMOVE, 0),
                Err(LxError::EINVAL),
                "to nothing"
            );
            assert!(canary_holds(canary));
        })
    });
}
