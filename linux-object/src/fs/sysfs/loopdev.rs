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
