//! `/sys/block/dm-N`: what `dmsetup`, `lsblk` and xfstests read of a mapped
//! device -- its number and size, `dm/name` (how `libdevmapper` names a
//! device from its number), `dm/suspended`, the block sizes in `queue/`,
//! and the disks it sits on in `slaves/`.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;

use rcore_fs::vfs::{FileSystem, FileType, FsError, INode, Metadata, PollStatus, Result};

use super::{dir_metadata, ino, nth_entry, Pseudo, SysBlockDirINode, SysFS};
use crate::fs::dm::{self, DmDevice};

/// The mapped devices' names, `dm-N`, by minor.
pub(super) fn names() -> Vec<String> {
    dm::devices()
        .iter()
        .map(|d| String::from(d.node_name()))
        .collect()
}

pub(super) fn find(name: &str) -> Option<Arc<dyn INode>> {
    dm::by_node_name(name).map(|dev| {
        Arc::new(SysDm {
            dev,
            part: Part::Top,
        }) as Arc<dyn INode>
    })
}

fn text(s: String) -> Arc<dyn INode> {
    Arc::new(Pseudo::new(&s, FileType::File))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Top,
    Queue,
    Dm,
    Slaves,
}

/// `/sys/block/dm-N` and its directories.
struct SysDm {
    dev: Arc<DmDevice>,
    part: Part,
}

const TOP: [&str; 8] = [
    "dev",
    "size",
    "ro",
    "removable",
    "range",
    "queue",
    "dm",
    "slaves",
];
const QUEUE: [&str; 4] = [
    "logical_block_size",
    "physical_block_size",
    "minimum_io_size",
    "rotational",
];
const DM_FILES: [&str; 4] = ["name", "uuid", "suspended", "use_blk_mq"];

impl SysDm {
    fn at(&self, part: Part) -> Arc<dyn INode> {
        Arc::new(SysDm {
            dev: self.dev.clone(),
            part,
        })
    }

    /// The disks under the live table, by their `/sys/block` names.
    fn slaves(&self) -> Vec<String> {
        let Some(t) = self.dev.live_table() else {
            return Vec::new();
        };
        t.devices()
            .into_iter()
            .filter_map(|rdev| {
                let (major, minor) = (dm::rdev_major(rdev), dm::rdev_minor(rdev));
                match major {
                    crate::fs::loopdev::LOOP_MAJOR => Some(format!("loop{minor}")),
                    dm::DM_MAJOR => Some(format!("dm-{minor}")),
                    _ => crate::fs::devfs::blockhotplug::recorded_disks()
                        .into_iter()
                        .find(|(_, name, m)| {
                            *m == minor && crate::fs::devfs::blockdev::block_major(name) == major
                        })
                        .map(|(_, name, _)| name),
                }
            })
            .collect()
    }
}

impl INode for SysDm {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        let k = match self.part {
            Part::Top => 0,
            Part::Queue => 1,
            Part::Dm => 2,
            Part::Slaves => 3,
        };
        Ok(dir_metadata(ino::DM_DEV + 4 * self.dev.minor() + k))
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
        if name == "." {
            return Ok(self.at(self.part));
        }
        if name == ".." {
            return match self.part {
                Part::Top => Ok(Arc::new(SysBlockDirINode)),
                _ => Ok(self.at(Part::Top)),
            };
        }
        match self.part {
            Part::Top => match name {
                "dev" => Ok(text(format!("{}:{}\n", dm::DM_MAJOR, dev.minor()))),
                "size" => Ok(text(format!("{}\n", dev.block_count()))),
                "ro" => Ok(text(format!("{}\n", dev.read_only() as u8))),
                "removable" => Ok(text(String::from("0\n"))),
                "range" => Ok(text(String::from("1\n"))),
                "queue" => Ok(self.at(Part::Queue)),
                "dm" => Ok(self.at(Part::Dm)),
                "slaves" => Ok(self.at(Part::Slaves)),
                _ => Err(FsError::EntryNotFound),
            },
            Part::Queue => match name {
                "logical_block_size" | "physical_block_size" | "minimum_io_size" => {
                    Ok(text(format!("{}\n", dev.logical_block_size())))
                }
                "rotational" => Ok(text(String::from("0\n"))),
                _ => Err(FsError::EntryNotFound),
            },
            Part::Dm => match name {
                "name" => Ok(text(format!("{}\n", dev.name()))),
                "uuid" => Ok(text(format!("{}\n", dev.uuid().unwrap_or_default()))),
                "suspended" => Ok(text(format!("{}\n", dev.suspended() as u8))),
                "use_blk_mq" => Ok(text(String::from("0\n"))),
                _ => Err(FsError::EntryNotFound),
            },
            Part::Slaves => {
                if self.slaves().iter().any(|s| s == name) {
                    Ok(Arc::new(Pseudo::new(
                        &format!("../../{name}"),
                        FileType::SymLink,
                    )))
                } else {
                    Err(FsError::EntryNotFound)
                }
            }
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match self.part {
            Part::Top => nth_entry(id, &TOP),
            Part::Queue => nth_entry(id, &QUEUE),
            Part::Dm => nth_entry(id, &DM_FILES),
            Part::Slaves => nth_entry(id, &self.slaves()),
        }
    }
}
