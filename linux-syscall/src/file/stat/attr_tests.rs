//! `statx`'s `stx_attributes`: the `chattr` flags a filesystem keeps, in
//! the `STATX_ATTR_*` bits that share their values (generic/424).
//! Compressed (`chattr +c`, 0x4) was left out, so a btrfs file asked to
//! compress did not say so.
//!
//! Fixed pids live in 47_66x.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::string::String;
use core::convert::TryInto;
use core::mem::offset_of;
use linux_object::fs::{File, OpenFlags};
use linux_object::process::LinuxProcess;
use rcore_fs::vfs::{FileType, INode, Metadata, PollStatus, Timespec};
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, ROOT_JOB};

const STATX_ATTR_COMPRESSED: u64 = 0x4;
const STATX_ATTR_IMMUTABLE: u64 = 0x10;
const STATX_ATTR_APPEND: u64 = 0x20;
const STATX_ATTR_NODUMP: u64 = 0x40;
const AT_EMPTY_PATH: usize = 0x1000;

/// A file whose `FS_IOC_GETFLAGS` answers `flags`.
struct Flagged(u32);

impl INode for Flagged {
    fn read_at(&self, _: usize, _: &mut [u8]) -> rcore_fs::vfs::Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _: usize, buf: &[u8]) -> rcore_fs::vfs::Result<usize> {
        Ok(buf.len())
    }
    fn poll(&self) -> rcore_fs::vfs::Result<PollStatus> {
        Ok(PollStatus::default())
    }
    fn metadata(&self) -> rcore_fs::vfs::Result<Metadata> {
        let t = Timespec { sec: 0, nsec: 0 };
        Ok(Metadata {
            dev: 1,
            inode: 77,
            size: 0,
            blk_size: 4096,
            blocks: 0,
            atime: t,
            mtime: t,
            ctime: t,
            type_: FileType::File,
            mode: 0o644,
            nlinks: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
        })
    }
    fn fs_flags(&self) -> Option<u32> {
        Some(self.0)
    }
    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }
}

/// `(stx_attributes, stx_attributes_mask)` of a file whose flags are `fl`.
fn attributes_of(pid: KoID, fl: u32) -> (u64, u64) {
    let lp = LinuxProcess::new(RamFS::new(), 0);
    let proc = Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "statx-attr", lp).unwrap();
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let fd: i32 = sys
                .linux_process()
                .add_file(File::new(
                    Arc::new(Flagged(fl)),
                    OpenFlags::RDONLY,
                    String::from("/flagged"),
                ))
                .unwrap()
                .into();
            let empty = b"\0";
            let mut buf = [0u8; 256];
            sys.sys_statx(
                FileDesc::from(fd),
                UserInPtr::from(empty.as_ptr() as usize),
                AT_EMPTY_PATH,
                0x7ff,
                UserOutPtr::from(buf.as_mut_ptr() as usize),
            )
            .unwrap();
            let word = |at: usize| u64::from_ne_bytes(buf[at..at + 8].try_into().unwrap());
            (
                word(offset_of!(Statx, stx_attributes)),
                word(offset_of!(Statx, stx_attributes_mask)),
            )
        })
    })
}

#[test]
fn a_compressed_file_says_so_in_statx() {
    let (attrs, mask) = attributes_of(47_660, 0x4);
    assert_eq!(attrs & STATX_ATTR_COMPRESSED, STATX_ATTR_COMPRESSED);
    assert_eq!(mask & STATX_ATTR_COMPRESSED, STATX_ATTR_COMPRESSED);
}

#[test]
fn each_chattr_flag_is_its_own_attribute() {
    let (attrs, mask) = attributes_of(47_661, 0x10 | 0x40);
    let known =
        STATX_ATTR_COMPRESSED | STATX_ATTR_IMMUTABLE | STATX_ATTR_APPEND | STATX_ATTR_NODUMP;
    assert_eq!(attrs & known, STATX_ATTR_IMMUTABLE | STATX_ATTR_NODUMP);
    assert_eq!(
        mask & known,
        known,
        "a known attribute missing from the mask"
    );
}
