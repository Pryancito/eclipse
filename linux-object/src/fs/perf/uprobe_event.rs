//! A perf event of the `uprobe` PMU: a counter of the hits of a probe (or,
//! with the `retprobe` bit, of the returns) on an offset of a file, in the
//! processes the event follows ([`crate::uprobe`]).
//!
//! `perf_event_open` names the file by path (`config1`) and the
//! instruction by its offset in the file (`config2`), which is where the
//! probe goes in every executable mapping of that file covering it. The
//! event's `read` gives the count, as any counting event's.

use super::*;
use crate::process::ProcessExt;
use crate::uprobe::{self, Consumer};
use alloc::collections::BTreeMap;
use alloc::string::String;
use zircon_object::task::Process;
use zircon_object::vm::MMUFlags;

/// What [`PerfEvent`] counts the hits with.
struct Hits(Weak<Mutex<PerfInner>>);

impl Consumer for Hits {
    fn hit(&self) {
        if let Some(inner) = self.0.upgrade() {
            let mut inner = inner.lock();
            if inner.enabled {
                inner.count = inner.count.wrapping_add(1);
            }
        }
    }
}

/// The file a probe is on: its device and inode.
pub type FileId = (u64, u64);

/// The addresses in `proc` at which the file `file` is mapped executable
/// at `offset`.
fn addresses(proc: &Process, file: FileId, offset: u64) -> Vec<usize> {
    let Some(rows) = proc.vmar().try_mappings_dump() else {
        return Vec::new();
    };
    let Some(lp) = proc.try_linux() else {
        return Vec::new();
    };
    let mut ids: BTreeMap<String, Option<FileId>> = BTreeMap::new();
    let mut out = Vec::new();
    for row in rows {
        if !row.flags.contains(MMUFlags::EXECUTE) || !row.name.starts_with('/') {
            continue;
        }
        let id = *ids.entry(row.name.clone()).or_insert_with(|| {
            lp.lookup_inode_at_by(FileDesc::CWD, &row.name, true, crate::fs::Walker::Kernel)
                .ok()
                .and_then(|i| i.metadata().ok())
                .map(|m| (m.dev as u64, m.inode as u64))
        });
        let start = row.file_offset as u64;
        let len = (row.end - row.start) as u64;
        if id == Some(file) && (start..start + len).contains(&offset) {
            out.push(row.start + (offset - start) as usize);
        }
    }
    out
}

impl PerfEvent {
    /// Put the probe this event counts into each of `targets` wherever it
    /// maps `file` executable at `offset`. On a refusal nothing stays put.
    pub fn attach_uprobe(
        self: &Arc<Self>,
        targets: &[Arc<Process>],
        file: FileId,
        offset: u64,
        ret: bool,
    ) -> LxResult {
        let hits: Arc<dyn Consumer> = Arc::new(Hits(Arc::downgrade(&self.inner)));
        *self.probe.lock() = Some(hits.clone());
        for proc in targets {
            let vmar = proc.vmar();
            for addr in addresses(proc, file, offset) {
                if let Err(e) = uprobe::register(&vmar, addr, ret, &hits) {
                    uprobe::unregister(&hits);
                    *self.probe.lock() = None;
                    return Err(match e {
                        uprobe::Error::Fault => LxError::EFAULT,
                        uprobe::Error::NoMemory => LxError::ENOMEM,
                        uprobe::Error::Unsupported => LxError::EOPNOTSUPP,
                    });
                }
            }
        }
        Ok(())
    }
}
