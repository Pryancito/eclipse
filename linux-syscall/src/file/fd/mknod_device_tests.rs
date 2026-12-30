//! A device node `mknod` makes outside `/dev` opens the device its number
//! names: a `/dev/null` made in a chroot swallows what is written to it and
//! a `/dev/zero` there reads zeros (xfstests generic/306). The node opened
//! as an empty file before, so the write stayed in it and the read found
//! nothing.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use linux_object::process::LinuxProcess;
use rcore_fs::vfs::{make_rdev, FileType};
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, ROOT_JOB};

const O_RDWR: usize = 2;
const O_PATH: usize = 0o10_000_000;
const S_IFCHR: usize = 0o020_000;

fn a_process(pid: KoID) -> Arc<Process> {
    let lp = LinuxProcess::new(RamFS::new(), 0);
    lp.root_inode()
        .create("mkdev", FileType::Dir, 0o755)
        .unwrap();
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "mkdev", lp).unwrap()
}

fn c(path: &str) -> String {
    alloc::format!("{}\0", path)
}

fn mknod(sys: &Syscall<'_>, path: &str, major: usize, minor: usize) {
    let path = c(path);
    let dev = make_rdev(major, minor);
    sys.sys_mknodat(
        FileDesc::CWD,
        UserInPtr::from(path.as_ptr() as usize),
        S_IFCHR | 0o666,
        dev,
    )
    .unwrap();
}

fn open(sys: &Syscall<'_>, path: &str, flags: usize) -> LxResult<FileDesc> {
    let path = c(path);
    let fd = sys.sys_openat(
        FileDesc::CWD,
        UserInPtr::from(path.as_ptr() as usize),
        flags,
        0,
    )?;
    Ok(FileDesc::from(fd as i32))
}

#[test]
fn a_mknod_node_opens_the_device_its_number_names() {
    let proc = a_process(49_920);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            mknod(sys, "/mkdev/null", 1, 3);
            mknod(sys, "/mkdev/zero", 1, 5);
            mknod(sys, "/mkdev/nothing", 250, 250);
            let lp = sys.linux_process();

            let null = lp
                .get_file_like(open(sys, "/mkdev/null", O_RDWR).unwrap())
                .unwrap();
            assert_eq!(null.write(b"gone"), Ok(4));
            let mut buf = [9u8; 8];
            assert_eq!(null.read(&mut buf).await, Ok(0), "/dev/null reads nothing");
            let node = lp.lookup_inode("/mkdev/null").unwrap();
            assert_eq!(
                node.metadata().unwrap().size,
                0,
                "the write went into the node"
            );

            let zero = lp
                .get_file_like(open(sys, "/mkdev/zero", O_RDWR).unwrap())
                .unwrap();
            assert_eq!(zero.read(&mut buf).await, Ok(8));
            assert_eq!(buf, [0u8; 8]);

            assert_eq!(
                open(sys, "/mkdev/nothing", O_RDWR).err(),
                Some(LxError::ENXIO)
            );
            assert!(
                open(sys, "/mkdev/nothing", O_PATH).is_ok(),
                "O_PATH opens no device"
            );
        })
    });
}
