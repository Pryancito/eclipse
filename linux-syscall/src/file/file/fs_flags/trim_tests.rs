//! `FITRIM` on a btrfs mounted without its log replayed (`norecovery`,
//! `nologreplay`, `rescue=nologreplay`, `rescue=all`) is `EROFS`
//! (generic/537): space the trim would hand back to the disk may be what
//! the unreplayed log still names. Eclipse trimmed it.
//!
//! The mount options are what is asked here, so the mounts are of a type
//! this kernel records and makes nothing for: the file under each is the
//! one the process put there.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use linux_object::fs::OpenFlags;
use rcore_fs::vfs::FileType;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, ROOT_JOB};

const FITRIM: u32 = 0xc018_5879;

fn c(s: &str) -> String {
    format!("{}\0", s)
}

fn ptr(s: &Option<String>) -> UserInPtr<u8> {
    UserInPtr::from(s.as_ref().map_or(0, |s| s.as_ptr() as usize))
}

/// `FITRIM` of the whole disk on the file `f` under a mount with `opts`.
async fn trim_under(
    sys: &crate::Syscall<'_>,
    top: &str,
    name: &str,
    opts: &str,
) -> Option<LxResult<usize>> {
    let lp = sys.linux_process();
    let dir = lp
        .root_inode()
        .lookup(top)
        .unwrap()
        .create(name, FileType::Dir, 0o755)
        .unwrap();
    let f = dir.create("f", FileType::File, 0o644).unwrap();
    let (source, target, fstype) = (
        Some(c("none")),
        Some(c(&format!("/{}/{}", top, name))),
        Some(c("debugfs")),
    );
    let data = (!opts.is_empty()).then(|| c(opts));
    let got = sys
        .sys_mount(ptr(&source), ptr(&target), ptr(&fstype), 0, ptr(&data))
        .await;
    assert_eq!(got, Ok(0), "mount -o {:?}", opts);
    let file = File::new(f, OpenFlags::RDONLY, format!("/{}/{}/f", top, name));
    let mut range: [u64; 3] = [0, u64::MAX, 0];
    let r = fs_flags_ioctl(lp, &file, FITRIM, range.as_mut_ptr() as usize);
    let _ = sys.sys_umount2(ptr(&Some(c(&format!("/{}/{}", top, name)))), 2);
    r
}

#[test]
fn fitrim_without_log_replay_is_erofs() {
    let top = "trim537";
    let lp = LinuxProcess::new(RamFS::new(), 0);
    lp.root_inode().create(top, FileType::Dir, 0o755).unwrap();
    let proc = Process::create_with_fixed_id_ext(&ROOT_JOB, 49_537, top, lp).unwrap();
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            for (i, opts) in [
                "norecovery",
                "nologreplay",
                "rescue=nologreplay",
                "rescue=all",
                "ro,norecovery",
            ]
            .iter()
            .enumerate()
            {
                let got = trim_under(sys, top, &format!("m{}", i), opts).await;
                assert_eq!(got, Some(Err(LxError::EROFS)), "FITRIM with -o {}", opts);
            }
            // With the log replayed, the trim goes on to the filesystem.
            for (i, opts) in ["", "rescue=usebackuproot", "noatime"].iter().enumerate() {
                let got = trim_under(sys, top, &format!("k{}", i), opts).await;
                assert_ne!(got, Some(Err(LxError::EROFS)), "FITRIM with -o {:?}", opts);
            }
        })
    });
}
