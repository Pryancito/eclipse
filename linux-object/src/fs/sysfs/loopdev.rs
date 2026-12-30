//! `/sys/block/loopN`: what `losetup` and `lsblk` read of a loop device.
//!
//! Linux lists every loop device there, bound or not, with its `dev`,
//! `size` and `ro`, and a `loop/` directory only while it is bound:
//! `losetup -a` lists the devices that have one, and
//! `loop/backing_file` is the file it names for each.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;

use rcore_fs::vfs::{FileSystem, FileType, FsError, INode, Metadata, PollStatus, Result};

use super::{dir_metadata, ino, nth_entry, Pseudo, SysBlockDirINode, SysFS};
use crate::fs::loopdev::{
    self, LoopBlock, LO_FLAGS_AUTOCLEAR, LO_FLAGS_DIRECT_IO, LO_FLAGS_PARTSCAN,
};

/// The loop devices' names, in index order.
pub(super) fn names() -> Vec<String> {
    loopdev::devices()
        .iter()
        .map(|d| String::from(d.node_name()))
        .collect()
}

pub(super) fn find(name: &str) -> Option<Arc<dyn INode>> {
    loopdev::by_name(name).map(|dev| Arc::new(SysLoopDev { dev }) as Arc<dyn INode>)
}

fn text(s: String) -> Arc<dyn INode> {
    Arc::new(Pseudo::new(&s, FileType::File))
}

fn dir_poll() -> Result<PollStatus> {
    Ok(PollStatus {
        read: true,
        write: false,
        error: false,
        hangup: false,
    })
}

/// `/sys/block/loopN`.
struct SysLoopDev {
    dev: Arc<LoopBlock>,
}

impl SysLoopDev {
    fn entries(&self) -> Vec<&'static str> {
        let mut e = alloc::vec!["dev", "size", "ro", "removable", "range", "queue"];
        if self.dev.is_bound() {
            e.push("loop");
        }
        e
    }
}

impl INode for SysLoopDev {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        dir_poll()
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::LOOP_DEV + 3 * self.dev.index()))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(SysFS)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        use zcore_drivers::scheme::BlockScheme;
        let dev = &self.dev;
        match name {
            "." => Ok(Arc::new(SysLoopDev { dev: dev.clone() })),
            ".." => Ok(Arc::new(SysBlockDirINode)),
            "dev" => Ok(text(format!("{}:{}\n", loopdev::LOOP_MAJOR, dev.index()))),
            "size" => Ok(text(format!("{}\n", dev.block_count()))),
            "ro" => Ok(text(format!("{}\n", dev.read_only() as u8))),
            "removable" => Ok(text(String::from("0\n"))),
            "range" => Ok(text(String::from("1\n"))),
            "queue" => Ok(Arc::new(SysLoopQueue { dev: dev.clone() })),
            "loop" if dev.is_bound() => Ok(Arc::new(SysLoopAttrs { dev: dev.clone() })),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &self.entries())
    }
}

/// `/sys/block/loopN/queue`: the block sizes `mkfs` and `lsblk -t` read.
struct SysLoopQueue {
    dev: Arc<LoopBlock>,
}

const QUEUE_FILES: [&str; 4] = [
    "logical_block_size",
    "physical_block_size",
    "minimum_io_size",
    "rotational",
];

impl INode for SysLoopQueue {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        dir_poll()
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::LOOP_DEV + 3 * self.dev.index() + 1))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(SysFS)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        use zcore_drivers::scheme::BlockScheme;
        let bs = self.dev.logical_block_size();
        match name {
            "." => Ok(Arc::new(SysLoopQueue {
                dev: self.dev.clone(),
            })),
            ".." => Ok(Arc::new(SysLoopDev {
                dev: self.dev.clone(),
            })),
            "logical_block_size" | "physical_block_size" | "minimum_io_size" => {
                Ok(text(format!("{bs}\n")))
            }
            "rotational" => Ok(text(String::from("0\n"))),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &QUEUE_FILES)
    }
}

/// `/sys/block/loopN/loop`, there while the device is bound.
struct SysLoopAttrs {
    dev: Arc<LoopBlock>,
}

const LOOP_FILES: [&str; 6] = [
    "backing_file",
    "offset",
    "sizelimit",
    "autoclear",
    "partscan",
    "dio",
];

impl INode for SysLoopAttrs {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        dir_poll()
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::LOOP_DEV + 3 * self.dev.index() + 2))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(SysFS)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        let dev = &self.dev;
        if name == "." {
            return Ok(Arc::new(SysLoopAttrs { dev: dev.clone() }));
        }
        if name == ".." {
            return Ok(Arc::new(SysLoopDev { dev: dev.clone() }));
        }
        // Gone while it was being read: the directory is gone with it.
        let (offset, sizelimit, flags) = dev.geometry().ok_or(FsError::EntryNotFound)?;
        let flag = |f: u32| text(format!("{}\n", (flags & f != 0) as u8));
        match name {
            "backing_file" => {
                let path = dev.backing_path().ok_or(FsError::EntryNotFound)?;
                Ok(text(format!("{path}\n")))
            }
            "offset" => Ok(text(format!("{offset}\n"))),
            "sizelimit" => Ok(text(format!("{sizelimit}\n"))),
            "autoclear" => Ok(flag(LO_FLAGS_AUTOCLEAR)),
            "partscan" => Ok(flag(LO_FLAGS_PARTSCAN)),
            "dio" => Ok(flag(LO_FLAGS_DIRECT_IO)),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &LOOP_FILES)
    }
}

/// `/sys/dev/block`: `MAJ:MIN` links to the disks' directories, which is
/// how `libblkid` and `losetup` find a device's sysfs from its number. It
/// has the loop devices, as `../../block/loopN`.
pub(super) struct SysDevBlockDir;

impl INode for SysDevBlockDir {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        dir_poll()
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::DEV_BLOCK))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(SysFS)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => return Ok(Arc::new(SysDevBlockDir)),
            ".." => return Ok(Arc::new(super::SysDevDirINode)),
            _ => {}
        }
        let node = if let Some(minor) = name.strip_prefix(&format!("{}:", loopdev::LOOP_MAJOR)) {
            let dev = loopdev::by_name(&format!("loop{minor}")).ok_or(FsError::EntryNotFound)?;
            String::from(dev.node_name())
        } else {
            let minor = name
                .strip_prefix(&format!("{}:", crate::fs::dm::DM_MAJOR))
                .ok_or(FsError::EntryNotFound)?;
            let dev = crate::fs::dm::by_node_name(&format!("dm-{minor}"))
                .ok_or(FsError::EntryNotFound)?;
            String::from(dev.node_name())
        };
        Ok(Arc::new(Pseudo::new(
            &format!("../../block/{node}"),
            FileType::SymLink,
        )))
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        let mut names: Vec<String> = loopdev::devices()
            .iter()
            .map(|d| format!("{}:{}", loopdev::LOOP_MAJOR, d.index()))
            .collect();
        names.extend(
            crate::fs::dm::devices()
                .iter()
                .map(|d| format!("{}:{}", crate::fs::dm::DM_MAJOR, d.minor())),
        );
        nth_entry(id, &names)
    }
}

#[cfg(test)]
mod tests {
    use super::super::SYS_ROOT;
    use super::*;
    use crate::fs::loopdev::BackingFile;
    use rcore_fs_ramfs::RamFS;

    fn read(inode: Arc<dyn INode>) -> String {
        let mut buf = [0u8; 256];
        let n = inode.read_at(0, &mut buf).unwrap();
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }

    #[test]
    fn a_bound_loop_device_is_found_by_name_and_by_number() {
        let dev = loopdev::add(3000).unwrap();
        let fs = RamFS::new();
        let f = fs
            .root_inode()
            .create("img", FileType::File, 0o644)
            .unwrap();
        f.resize(4096).unwrap();
        let by_name = SYS_ROOT.lookup_follow("block/loop3000", 4).unwrap();
        assert!(by_name.find("loop").is_err(), "no loop/ while unbound");
        assert_eq!(read(by_name.find("dev").unwrap()), "7:3000\n");
        assert_eq!(read(by_name.find("size").unwrap()), "0\n");
        dev.bind(
            BackingFile {
                inode: f,
                path: String::from("/tmp/x.img"),
                writable: true,
            },
            true,
            None,
        )
        .unwrap();
        let backing = SYS_ROOT
            .lookup_follow("dev/block/7:3000/loop/backing_file", 8)
            .unwrap();
        assert_eq!(read(backing), "/tmp/x.img\n");
        assert_eq!(read(by_name.find("size").unwrap()), "8\n");
        let names: Vec<String> = (0..)
            .map_while(|i| {
                SYS_ROOT
                    .lookup_follow("block", 4)
                    .unwrap()
                    .get_entry(i)
                    .ok()
            })
            .collect();
        assert!(names.iter().any(|n| n == "loop3000"));
        assert!(SYS_ROOT.lookup_follow("dev/block/7:03000", 8).is_err());
        dev.clear().unwrap();
    }
}
