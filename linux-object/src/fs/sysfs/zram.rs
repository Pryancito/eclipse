//! `/sys/block/zramN`: what `zramctl`, LTP's zram tests and a swap setup
//! script read and write of a zram device: `disksize`, `reset`,
//! `comp_algorithm`, `mem_limit`, `mem_used_max`, `max_comp_streams`, the
//! counters in `mm_stat` and `io_stat`, and the block sizes in `queue/`.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;

use rcore_fs::vfs::{FileSystem, FileType, FsError, INode, Metadata, PollStatus, Result};

use super::{dir_metadata, ino, nth_entry, Pseudo, SysBlockDirINode, SysFS, SYSFS_DEV};
use crate::error::LxError;
use crate::fs::zram::{self, Zram, ZRAM_MAJOR};

pub(super) fn names() -> Vec<String> {
    zram::names()
}

pub(super) fn find(name: &str) -> Option<Arc<dyn INode>> {
    zram::by_name(name).map(|dev| Arc::new(SysZram { dev, queue: false }) as Arc<dyn INode>)
}

const TOP: [&str; 16] = [
    "dev",
    "size",
    "ro",
    "removable",
    "range",
    "queue",
    "disksize",
    "initstate",
    "reset",
    "comp_algorithm",
    "max_comp_streams",
    "mem_limit",
    "mem_used_max",
    "mm_stat",
    "io_stat",
    "debug_stat",
];
const QUEUE: [&str; 4] = [
    "logical_block_size",
    "physical_block_size",
    "minimum_io_size",
    "rotational",
];

/// The attributes a write changes.
const WRITABLE: [&str; 6] = [
    "disksize",
    "reset",
    "comp_algorithm",
    "max_comp_streams",
    "mem_limit",
    "mem_used_max",
];

/// `/sys/block/zramN` or its `queue/`.
struct SysZram {
    dev: Arc<Zram>,
    queue: bool,
}

fn text(s: String) -> Arc<dyn INode> {
    Arc::new(Pseudo::new(&s, FileType::File))
}

impl INode for SysZram {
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
            ino::ZRAM_DEV + 32 * self.dev.index() + self.queue as usize,
        ))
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
        match (self.queue, name) {
            (q, ".") => Ok(Arc::new(SysZram {
                dev: dev.clone(),
                queue: q,
            })),
            (false, "..") => Ok(Arc::new(SysBlockDirINode)),
            (true, "..") => Ok(Arc::new(SysZram {
                dev: dev.clone(),
                queue: false,
            })),
            (false, "dev") => Ok(text(format!("{}:{}\n", ZRAM_MAJOR, dev.index()))),
            (false, "size") => Ok(text(format!("{}\n", dev.block_count()))),
            (false, "ro" | "removable") => Ok(text(String::from("0\n"))),
            (false, "range") => Ok(text(String::from("1\n"))),
            (false, "queue") => Ok(Arc::new(SysZram {
                dev: dev.clone(),
                queue: true,
            })),
            (false, n) if TOP.contains(&n) => {
                let i = TOP.iter().position(|t| *t == n).unwrap();
                Ok(Arc::new(Attr {
                    dev: dev.clone(),
                    name: TOP[i],
                    slot: i,
                }))
            }
            (true, "rotational") => Ok(text(String::from("0\n"))),
            (true, n) if QUEUE.contains(&n) => Ok(text(format!("{}\n", dev.logical_block_size()))),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        if self.queue {
            nth_entry(id, &QUEUE)
        } else {
            nth_entry(id, &TOP)
        }
    }
}

/// One attribute of `/sys/block/zramN` that is read fresh, or written.
struct Attr {
    dev: Arc<Zram>,
    name: &'static str,
    slot: usize,
}

impl Attr {
    fn value(&self) -> String {
        let dev = &self.dev;
        let s = dev.stats();
        match self.name {
            "disksize" => format!("{}\n", dev.disksize()),
            "initstate" => format!("{}\n", (dev.disksize() != 0) as u8),
            // Linux 6.x lists every algorithm built in, the one in use in
            // brackets.
            "comp_algorithm" => {
                let now = dev.algo().name();
                let mut out = String::new();
                for name in zram::Algo::NAMES {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    if name == now {
                        out.push('[');
                        out.push_str(name);
                        out.push(']');
                    } else {
                        out.push_str(name);
                    }
                }
                out.push('\n');
                out
            }
            "max_comp_streams" => format!("{}\n", kernel_hal::cpu::cpu_count().max(1)),
            "mem_limit" => format!("{}\n", dev.mem_limit()),
            "mem_used_max" => format!("{}\n", s.max_frames * 4096),
            // orig_data_size compr_data_size mem_used_total mem_limit
            // mem_used_max same_pages pages_compacted huge_pages
            // huge_pages_since
            "mm_stat" => format!(
                "{:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8}\n",
                s.pages * 4096,
                s.compressed,
                dev.mem_used(),
                dev.mem_limit(),
                s.max_frames * 4096,
                s.zero_pages,
                0,
                s.whole_pages,
                s.whole_pages
            ),
            // failed_reads failed_writes invalid_io notify_free
            "io_stat" => format!(
                "{:>8} {:>8} {:>8} {:>8}\n",
                s.failed_reads, s.failed_writes, 0, 0
            ),
            "debug_stat" => String::from("version: 1\n       0\n"),
            _ => String::new(),
        }
    }

    fn store(&self, text: &str) -> core::result::Result<(), LxError> {
        let dev = &self.dev;
        match self.name {
            "disksize" => dev.set_disksize(zram::memparse(text).ok_or(LxError::EINVAL)?),
            "reset" => match text.trim().parse::<u64>() {
                Ok(0) => Ok(()),
                Ok(_) => dev.reset(),
                Err(_) => Err(LxError::EINVAL),
            },
            "comp_algorithm" => match text.trim() {
                _ if dev.disksize() != 0 => Err(LxError::EBUSY),
                name => dev.set_algo(zram::Algo::by_name(name).ok_or(LxError::EINVAL)?),
            },
            "max_comp_streams" => text
                .trim()
                .parse::<usize>()
                .map(drop)
                .map_err(|_| LxError::EINVAL),
            "mem_limit" => {
                dev.set_mem_limit(zram::memparse(text).ok_or(LxError::EINVAL)?);
                Ok(())
            }
            "mem_used_max" => match text.trim() {
                "0" => {
                    dev.reset_max();
                    Ok(())
                }
                _ => Err(LxError::EINVAL),
            },
            _ => Err(LxError::EACCES),
        }
    }
}

impl INode for Attr {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        // `reset` has nothing to say (Linux makes it write-only, 0200).
        if self.name == "reset" {
            return Ok(0);
        }
        let text = self.value();
        let bytes = text.as_bytes();
        if offset >= bytes.len() {
            return Ok(0);
        }
        let n = (bytes.len() - offset).min(buf.len());
        buf[..n].copy_from_slice(&bytes[offset..offset + n]);
        Ok(n)
    }
    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize> {
        if !WRITABLE.contains(&self.name) {
            return Err(FsError::NoPermission);
        }
        let text = core::str::from_utf8(buf).map_err(|_| FsError::InvalidParam)?;
        self.store(text).map_err(|e| match e {
            LxError::EBUSY => FsError::Busy,
            LxError::ENOMEM => FsError::NoMemory,
            LxError::EACCES => FsError::NoPermission,
            _ => FsError::InvalidParam,
        })?;
        Ok(buf.len())
    }
    fn resize(&self, _len: usize) -> Result<()> {
        Ok(())
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: WRITABLE.contains(&self.name),
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        let mut md = dir_metadata(ino::ZRAM_DEV + 32 * self.dev.index() + 2 + self.slot);
        md.dev = SYSFS_DEV;
        md.type_ = FileType::File;
        md.nlinks = 1;
        md.size = 4096;
        md.mode = match (WRITABLE.contains(&self.name), self.name) {
            (true, "reset") => 0o200,
            (true, _) => 0o644,
            _ => 0o444,
        };
        Ok(md)
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(SysFS)
    }
}
