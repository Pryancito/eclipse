//! `/sys/bus/event_source/devices/uprobe`: the PMU a `perf_event_open`
//! of a uprobe names by its `type`, and the `config` bit that makes it a
//! uretprobe (`format/retprobe`), which is what `perf probe -x`, libbpf
//! and `seccomp_bpf`'s `UPROBE` tests read before they open one.
//!
//! Only x86_64 has uprobes ([`crate::uprobe`]): elsewhere the bus is empty.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use core::any::Any;

use rcore_fs::vfs::{FileSystem, FileType, FsError, INode, Metadata, PollStatus, Result};

use super::{dir_metadata, ino, nth_entry, Pseudo, SysBusDirINode, SysFS};

/// A directory of the tree.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Dir {
    /// `/sys/bus/event_source`.
    Bus,
    /// `.../devices`.
    Devices,
    /// `.../devices/uprobe`.
    Uprobe,
    /// `.../devices/uprobe/format`.
    Format,
}

/// `/sys/bus/event_source` and what is under it.
pub(super) struct Node(pub(super) Dir);

const HAS_UPROBE: bool = cfg!(target_arch = "x86_64");

impl Node {
    fn entries(&self) -> &'static [&'static str] {
        match self.0 {
            Dir::Bus => &["devices"],
            Dir::Devices if HAS_UPROBE => &["uprobe"],
            Dir::Devices => &[],
            Dir::Uprobe => &["type", "format"],
            Dir::Format => &["retprobe", "ref_ctr_offset"],
        }
    }
}

fn text(s: String) -> Arc<dyn INode> {
    Arc::new(Pseudo::new(&s, FileType::File))
}

impl INode for Node {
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
        Ok(dir_metadata(
            ino::BUS_EVENT_SOURCE
                + match self.0 {
                    Dir::Bus => 0,
                    Dir::Devices => 1,
                    Dir::Uprobe => 2,
                    Dir::Format => 3,
                },
        ))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(SysFS)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        let up = |d| Ok(Arc::new(Node(d)) as Arc<dyn INode>);
        match (self.0, name) {
            (d, ".") => up(d),
            (Dir::Bus, "..") => Ok(Arc::new(SysBusDirINode)),
            (Dir::Devices, "..") => up(Dir::Bus),
            (Dir::Uprobe, "..") => up(Dir::Devices),
            (Dir::Format, "..") => up(Dir::Uprobe),
            (Dir::Bus, "devices") => up(Dir::Devices),
            (Dir::Devices, "uprobe") if HAS_UPROBE => up(Dir::Uprobe),
            (Dir::Uprobe, "type") => Ok(text(format!("{}\n", crate::uprobe::PMU_TYPE))),
            (Dir::Uprobe, "format") => up(Dir::Format),
            (Dir::Format, "retprobe") => {
                Ok(text(format!("config:{}\n", crate::uprobe::RETPROBE_BIT)))
            }
            (Dir::Format, "ref_ctr_offset") => Ok(text(String::from("config:32-63\n"))),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, self.entries())
    }
}

#[cfg(test)]
mod tests {
    use super::super::SYS_ROOT;
    use alloc::vec::Vec;
    use alloc::string::String;

    fn read(path: &str) -> String {
        let node = SYS_ROOT.lookup(path).unwrap();
        String::from_utf8(super::super::tree_tests::contents(&node)).unwrap()
    }

    fn names(path: &str) -> Vec<String> {
        let node = SYS_ROOT.lookup(path).unwrap();
        (0..)
            .map_while(|i| node.get_entry(i).ok())
            .filter(|n| n != "." && n != "..")
            .collect()
    }

    /// What `seccomp_bpf`'s `UPROBE` fixture and libbpf read.
    #[test]
    #[cfg(target_arch = "x86_64")]
    fn the_uprobe_pmu_says_its_type_and_its_retprobe_bit() {
        assert!(names("bus").contains(&String::from("event_source")));
        assert_eq!(names("bus/event_source/devices"), ["uprobe"]);
        assert_eq!(read("bus/event_source/devices/uprobe/type"), "7\n");
        assert_eq!(
            read("bus/event_source/devices/uprobe/format/retprobe"),
            "config:0\n"
        );
        assert_eq!(
            read("bus/event_source/devices/uprobe/format/ref_ctr_offset"),
            "config:32-63\n"
        );
        assert_eq!(
            SYS_ROOT
                .lookup("bus/event_source/devices/uprobe/format/..")
                .unwrap()
                .metadata()
                .unwrap()
                .inode,
            SYS_ROOT
                .lookup("bus/event_source/devices/uprobe")
                .unwrap()
                .metadata()
                .unwrap()
                .inode
        );
    }
}
