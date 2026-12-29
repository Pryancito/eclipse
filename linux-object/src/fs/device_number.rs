//! A device node made with `mknod` outside `/dev` (on a tmpfs, in a chroot)
//! opens the device its number names, as `chrdev_open` and `blkdev_open`
//! find the driver by `i_rdev`. It used to open the empty node itself, so a
//! `/dev/null` made in a chroot kept what was written to it and a
//! `/dev/zero` there read nothing (xfstests generic/306).

use super::DEVFS_ROOT;
use alloc::sync::Arc;
use rcore_fs::vfs::{FileType, INode};

/// How deep under `/dev` a device is looked for: `/dev/null`,
/// `/dev/dri/card0`, `/dev/snd/by-path/...` is not a device.
const DEPTH: usize = 2;

/// The node of `/dev` whose device number is `rdev`, if the kernel has one.
pub fn device_of_number(rdev: usize) -> Option<Arc<dyn INode>> {
    let root: Arc<dyn INode> = DEVFS_ROOT.lock().clone()?;
    find_in(&root, rdev, DEPTH)
}

fn find_in(dir: &Arc<dyn INode>, rdev: usize, depth: usize) -> Option<Arc<dyn INode>> {
    let mut subdirs = alloc::vec::Vec::new();
    // By name and then by node: the root of `/dev` has no `..` to give
    // metadata for, so asking for both at once stopped at the second entry.
    for id in 0.. {
        let Ok(name) = dir.get_entry(id) else {
            break;
        };
        if name == "." || name == ".." {
            continue;
        }
        let Ok(node) = dir.find(&name) else {
            continue;
        };
        let Ok(metadata) = node.metadata() else {
            continue;
        };
        match metadata.type_ {
            FileType::CharDevice | FileType::BlockDevice if metadata.rdev == rdev => {
                return Some(node);
            }
            FileType::Dir if depth > 1 => subdirs.push(node),
            _ => {}
        }
    }
    subdirs.iter().find_map(|sub| find_in(sub, rdev, depth - 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcore_fs::vfs::{make_rdev, FileSystem};
    use rcore_fs_ramfs::RamFS;

    #[test]
    fn a_number_the_kernel_has_is_its_device_and_reads_like_it() {
        // `/dev` is built the first time a process is made.
        let _lp = crate::process::LinuxProcess::new(RamFS::new(), 0);
        let zero = device_of_number(make_rdev(1, 5)).expect("/dev/zero");
        let mut buf = [7u8; 16];
        assert_eq!(zero.read_at(0, &mut buf).unwrap(), 16);
        assert_eq!(buf, [0u8; 16]);
        assert!(
            device_of_number(make_rdev(250, 250)).is_none(),
            "no such device"
        );
    }

    #[test]
    fn a_tmpfs_node_gives_its_number_and_a_file_gives_none() {
        let fs = RamFS::new();
        let root = fs.root_inode();
        let node = root
            .create2("null", FileType::CharDevice, 0o666, make_rdev(1, 3))
            .unwrap();
        assert_eq!(node.device_number(), Some(make_rdev(1, 3)));
        let file = root.create("f", FileType::File, 0o644).unwrap();
        assert_eq!(file.device_number(), None);
    }
}
