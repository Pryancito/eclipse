//! A huge, sparse anonymous mapping: 64 TiB reserved, two pages
//! touched. Linux reserves nothing for it (overcommit), forks it by
//! sharing its two pages, and frees it at once. None of it may walk the
//! range page by page, and the child sees the two bytes the parent
//! wrote, and nothing else.
//!
//! Fixed pids live in 63_83x here.

extern crate std;

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use linux_object::process::{LinuxProcess, ProcessExt};
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, ROOT_JOB};

const PAGE: usize = PAGE_SIZE;
/// 64 TiB: half of what an x86_64 process may map.
const HUGE: usize = 1 << 46;
/// `MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE | MAP_FIXED`.
const ANON_NORESERVE: usize = 0x22 | 0x4000 | 0x10;
/// 16 TiB up to 80 TiB. On the host the guest's pages are the test
/// binary's own addresses, so the two touched pages must stay clear of its
/// image (0x55..), libraries and stacks (0x7f..), which a top-down pick
/// near 128 TiB would land on.
const AT: usize = 1 << 44;
const RW: usize = 0x3;

fn touch(sys: &Syscall<'_>, at: usize, byte: u8) {
    sys.zircon_process()
        .vmar()
        .handle_page_fault(at, MMUFlags::WRITE | MMUFlags::USER)
        .unwrap();
    UserOutPtr::<u8>::from(at).write(byte).unwrap();
}

#[test]
fn sixty_four_tib_reserved_and_two_pages_touched_forks_and_goes_at_once() {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        63_830,
        "sparse",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    let parent = proc.clone();
    let took = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let start = std::time::Instant::now();
            let at = sys
                .sys_mmap(
                    AT,
                    HUGE,
                    RW,
                    ANON_NORESERVE,
                    FileDesc::from(-1i32 as usize),
                    0,
                )
                .await
                .expect("64 TiB of address space, nothing behind it");
            assert_eq!(at, AT);
            touch(sys, at, 1);
            touch(sys, at + HUGE - PAGE, 2);
            let child = Process::fork_from(&parent).expect("the fork");
            let seen = |p: &Arc<Process>, a: usize| {
                let mut b = [0u8; 1];
                p.vmar().read_memory(a, &mut b).map(|_| b[0])
            };
            assert_eq!(seen(&child, at).ok(), Some(1));
            assert_eq!(seen(&child, at + HUGE - PAGE).ok(), Some(2));
            assert_eq!(sys.sys_munmap(at, HUGE), Ok(0));
            drop(child);
            start.elapsed()
        })
    });
    assert!(
        took < std::time::Duration::from_secs(5),
        "a sparse 64 TiB cost {:?}",
        took
    );
}
