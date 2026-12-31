//! An anonymous `mmap` of a whole number of huge pages, with no address,
//! starts on a huge page (#3542).
//!
//! Linux does this since 6.7 (`__get_unmapped_area` hands such a request to
//! `thp_get_unmapped_area`), and liburing's `fixed-hugepage` test counts on
//! it: it reserves 4 MiB and puts a huge page at the start with
//! `MAP_FIXED`. Only the address changes, so a hint and a length that is not
//! a multiple of 2 MiB are left where the region puts them.
//!
//! Fixed pids live in 63_71x here.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::vec::Vec;
use linux_object::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, ROOT_JOB};

const HUGE: usize = 2 << 20;
const PAGE: usize = PAGE_SIZE;
/// `MAP_PRIVATE | MAP_ANONYMOUS`, and `PROT_READ | PROT_WRITE`.
const ANON_PRIVATE: usize = 0x22;
const RW: usize = 0x3;

async fn anon(sys: &Syscall<'_>, len: usize) -> usize {
    sys.sys_mmap(0, len, RW, ANON_PRIVATE, FileDesc::from(-1i32 as usize), 0)
        .await
        .expect("an anonymous mapping")
}

#[test]
fn whole_huge_pages_with_no_address_start_on_a_huge_page() {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        63_710,
        "thp",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut held = Vec::new();
            // One page between each, so the free space the region would
            // hand out next is never left on a huge page by chance.
            for (i, &len) in [HUGE, 2 * HUGE, HUGE, 3 * HUGE].iter().enumerate() {
                let odd = anon(sys, (i + 1) * PAGE).await;
                held.push((odd, (i + 1) * PAGE));
                let at = anon(sys, len).await;
                assert_eq!(at % HUGE, 0, "{} bytes landed at {:#x}", len, at);
                held.push((at, len));
            }
            for (at, len) in held {
                assert_eq!(sys.sys_munmap(at, len), Ok(0));
            }
        })
    });
}
