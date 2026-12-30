//! `/sys/kernel/mm/hugepages/hugepages-2048kB/`: the hugetlb pool
//! ([`crate::hugetlb`]) as Linux shows each huge page size
//! (`mm/hugetlb_sysfs.c`): `nr_hugepages`, `nr_hugepages_mempolicy` and
//! `nr_overcommit_hugepages` (writable by root), `free_hugepages`,
//! `resv_hugepages` and `surplus_hugepages`. LTP looks for the directory to
//! tell whether the kernel has huge pages at all. The one NUMA node's
//! `/sys/devices/system/node/node0/hugepages/hugepages-2048kB/` has the
//! node's three (`free_hugepages`, `nr_hugepages`, `surplus_hugepages`):
//! the whole pool, as on a machine with one node.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use core::any::Any;

use rcore_fs::vfs::{FileSystem, FileType, FsError, INode, Metadata, PollStatus, Result};

use super::{dir_metadata, nth_entry, SYSFS_DEV};
use crate::hugetlb as h;

/// First inode number; the nodes take the next ones in [`NODES`] order.
const FIRST: usize = 0x30000;

/// Who reads it, and how a write is taken (`None`: read-only).
type Knob = (&'static str, fn() -> usize, Option<fn(usize)>);

const FILES: [Knob; 6] = [
    ("free_hugepages", || h::counters().free, None),
    ("nr_hugepages", h::nr_hugepages, Some(h::set_nr_hugepages)),
    (
        "nr_hugepages_mempolicy",
        h::nr_hugepages,
        Some(h::set_nr_hugepages),
    ),
    (
        "nr_overcommit_hugepages",
        h::nr_overcommit_hugepages,
        Some(h::set_nr_overcommit_hugepages),
    ),
    ("resv_hugepages", || h::counters().rsvd, None),
    ("surplus_hugepages", || h::counters().surp, None),
];

/// What a node's size directory has (`hugetlb_sysfs.c`'s per-node group).
const NODE_FILES: [&str; 3] = ["free_hugepages", "nr_hugepages", "surplus_hugepages"];

/// The directory name of the one size.
fn size_dir() -> String {
    format!("hugepages-{}kB", h::HPAGE_SIZE / 1024)
}

/// `/sys/kernel/mm`, `/sys/kernel/mm/hugepages`, and the size's directory.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dir {
    Mm,
    Hugepages,
    Size,
    NodeHugepages,
    NodeSize,
}

/// `/sys/kernel/mm`.
pub(super) fn mm() -> Arc<dyn INode> {
    Arc::new(HugeDir(Dir::Mm))
}

/// `/sys/devices/system/node/node0/hugepages`.
pub(super) fn node0() -> Arc<dyn INode> {
    Arc::new(HugeDir(Dir::NodeHugepages))
}

struct HugeDir(Dir);

impl HugeDir {
    fn ino(&self) -> usize {
        FIRST + self.0 as usize
    }
    fn names(&self) -> alloc::vec::Vec<String> {
        match self.0 {
            Dir::Mm => alloc::vec![String::from("hugepages")],
            Dir::Hugepages | Dir::NodeHugepages => alloc::vec![size_dir()],
            Dir::Size => FILES.iter().map(|f| String::from(f.0)).collect(),
            Dir::NodeSize => NODE_FILES.iter().map(|&f| String::from(f)).collect(),
        }
    }
}

impl INode for HugeDir {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::IsDir)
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
        Ok(dir_metadata(self.ino()))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        super::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match (self.0, name) {
            (_, ".") => Ok(Arc::new(HugeDir(self.0))),
            (Dir::Mm, "..") => super::sys_fs().root_inode().find("kernel"),
            (Dir::Hugepages, "..") => Ok(Arc::new(HugeDir(Dir::Mm))),
            (Dir::Size, "..") => Ok(Arc::new(HugeDir(Dir::Hugepages))),
            (Dir::NodeHugepages, "..") => super::sys_fs()
                .root_inode()
                .find("devices")?
                .find("system")?
                .find("node")?
                .find("node0"),
            (Dir::NodeSize, "..") => Ok(Arc::new(HugeDir(Dir::NodeHugepages))),
            (Dir::NodeHugepages, n) if n == size_dir() => Ok(Arc::new(HugeDir(Dir::NodeSize))),
            (Dir::NodeSize, n) if NODE_FILES.contains(&n) => FILES
                .iter()
                .position(|f| f.0 == n)
                .map(|i| Arc::new(HugeFile(i, true)) as Arc<dyn INode>)
                .ok_or(FsError::EntryNotFound),
            (Dir::Mm, "hugepages") => Ok(Arc::new(HugeDir(Dir::Hugepages))),
            (Dir::Hugepages, n) if n == size_dir() => Ok(Arc::new(HugeDir(Dir::Size))),
            (Dir::Size, n) => FILES
                .iter()
                .position(|f| f.0 == n)
                .map(|i| Arc::new(HugeFile(i, false)) as Arc<dyn INode>)
                .ok_or(FsError::EntryNotFound),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &self.names())
    }
}

/// One of [`FILES`], and whether it is the node's.
struct HugeFile(usize, bool);

impl INode for HugeFile {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        let text = format!("{}\n", (FILES[self.0].1)());
        let bytes = text.as_bytes();
        if offset >= bytes.len() {
            return Ok(0);
        }
        let n = (bytes.len() - offset).min(buf.len());
        buf[..n].copy_from_slice(&bytes[offset..offset + n]);
        Ok(n)
    }
    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize> {
        let set = FILES[self.0].2.ok_or(FsError::NoPermission)?;
        let n = core::str::from_utf8(buf)
            .ok()
            .and_then(|t| t.trim().parse::<usize>().ok())
            .ok_or(FsError::InvalidParam)?;
        set(n);
        Ok(buf.len())
    }
    fn resize(&self, _len: usize) -> Result<()> {
        Ok(())
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: FILES[self.0].2.is_some(),
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        let mut md = dir_metadata(FIRST + 8 + self.0 + if self.1 { 8 } else { 0 });
        md.dev = SYSFS_DEV;
        md.type_ = FileType::File;
        md.nlinks = 1;
        md.size = 4096;
        md.mode = if FILES[self.0].2.is_some() {
            0o644
        } else {
            0o444
        };
        Ok(md)
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        super::sys_fs()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_node_has_its_three() {
        let size = node0().find("hugepages-2048kB").unwrap();
        for id in 0..3 {
            let name = size.get_entry(id).unwrap();
            assert!(size.find(&name).is_ok(), "{}", name);
        }
        assert!(size.find("resv_hugepages").is_err());
    }

    #[test]
    fn the_tree_is_there() {
        let size = mm()
            .find("hugepages")
            .unwrap()
            .find("hugepages-2048kB")
            .unwrap();
        for name in ["nr_hugepages", "free_hugepages", "surplus_hugepages"] {
            let f = size.find(name).unwrap();
            let mut b = [0u8; 16];
            let n = f.read_at(0, &mut b).unwrap();
            assert!(core::str::from_utf8(&b[..n])
                .unwrap()
                .trim()
                .parse::<usize>()
                .is_ok());
        }
        assert!(size
            .find("free_hugepages")
            .unwrap()
            .write_at(0, b"3")
            .is_err());
        assert!(size
            .find("nr_hugepages")
            .unwrap()
            .write_at(0, b"x")
            .is_err());
    }
}
