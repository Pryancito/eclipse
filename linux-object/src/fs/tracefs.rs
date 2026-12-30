//! tracefs (`fs/tracefs`, `kernel/trace`): where kprobe events are made,
//! switched on and read ([`crate::kprobe`]).
//!
//! One filesystem, as Linux has one tracing instance: it is
//! `/sys/kernel/tracing` and every `mount -t tracefs` elsewhere. What is in
//! it:
//!
//! ```text
//! kprobe_events             p:/-: lines make and remove probes; O_TRUNC removes all
//! kprobe_profile            hits and misses of each probe
//! available_filter_functions  the functions a probe can name
//! available_events          group:event of each probe
//! trace                     what enabled probes recorded; O_TRUNC empties it
//! tracing_on                0 stops writing to the trace
//! current_tracer            nop (the only one)
//! available_tracers         nop
//! events/enable             every event on (1), off (0)
//! events/<group>/enable     the group's
//! events/<group>/<event>/{enable,id,format}
//! ```
//!
//! Directories are `0750` and files `0640` (or `0440`), root's, as Linux
//! makes them (`TRACE_MODE_WRITE`): a probe is root's to make and its trace
//! root's to read. Every lookup is answered from the probe table, so a probe
//! made is there at once and one removed is gone; no path cache keeps any
//! of it ([`is_tracefs_dev`]).

use crate::kprobe::{self, Scope};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use rcore_fs::vfs::*;

/// `TRACEFS_MAGIC`.
pub const TRACEFS_MAGIC: u64 = 0x7472_6163;

lazy_static::lazy_static! {
    static ref DEV: usize = anon_dev();
    static ref FS: Arc<TraceFs> = Arc::new(TraceFs);
}

/// Whether tracefs was ever mounted outside `/sys`, where the path cache
/// could see it.
static ELSEWHERE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Whether tracefs was ever mounted outside `/sys`.
pub fn mounted_elsewhere() -> bool {
    ELSEWHERE.load(core::sync::atomic::Ordering::Relaxed)
}

/// A mount of tracefs outside `/sys`: the filesystem to put there.
pub fn for_mount() -> Arc<dyn FileSystem> {
    ELSEWHERE.store(true, core::sync::atomic::Ordering::Relaxed);
    trace_fs()
}

/// Whether `dev` is tracefs's: lookups there are not cached.
pub fn is_tracefs_dev(dev: usize) -> bool {
    lazy_static::initialize(&DEV);
    dev == *DEV
}

/// The filesystem.
pub struct TraceFs;

/// The one tracefs, for `/sys/kernel/tracing` and every mount of it.
pub fn trace_fs() -> Arc<dyn FileSystem> {
    FS.clone()
}

/// `/sys/kernel/tracing`.
pub fn root() -> Arc<dyn INode> {
    node(Kind::Root)
}

impl FileSystem for TraceFs {
    fn sync(&self) -> Result<()> {
        Ok(())
    }

    fn root_inode(&self) -> Arc<dyn INode> {
        root()
    }

    fn info(&self) -> FsInfo {
        FsInfo {
            bsize: 4096,
            frsize: 4096,
            blocks: 0,
            bfree: 0,
            bavail: 0,
            files: 0,
            ffree: 0,
            namemax: 255,
            ftype: TRACEFS_MAGIC,
        }
    }

    fn as_any_ref(&self) -> Option<&dyn Any> {
        Some(self)
    }
}

/// What a node is.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Kind {
    Root,
    KprobeEvents,
    KprobeProfile,
    Functions,
    AvailableEvents,
    Trace,
    TracingOn,
    CurrentTracer,
    AvailableTracers,
    Events,
    EventsEnable,
    Group(String),
    GroupEnable(String),
    Event(String, String),
    EventEnable(String, String),
    EventId(String, String),
    EventFormat(String, String),
}

const ROOT_FILES: [&str; 9] = [
    "available_events",
    "available_filter_functions",
    "available_tracers",
    "current_tracer",
    "events",
    "kprobe_events",
    "kprobe_profile",
    "trace",
    "tracing_on",
];

const EVENT_FILES: [&str; 3] = ["enable", "format", "id"];

fn node(kind: Kind) -> Arc<dyn INode> {
    Arc::new(TraceNode { kind })
}

/// FNV-1a of a name, for the inode of what has no number of its own.
fn name_hash(parts: &[&str]) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in parts {
        for b in p.bytes().chain(core::iter::once(b'/')) {
            h ^= b as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
    }
    (h as usize & 0x0fff_ffff) << 4
}

struct TraceNode {
    kind: Kind,
}

impl TraceNode {
    fn is_dir(&self) -> bool {
        matches!(
            self.kind,
            Kind::Root | Kind::Events | Kind::Group(_) | Kind::Event(..)
        )
    }

    fn inode_number(&self) -> usize {
        match &self.kind {
            Kind::Root => 1,
            Kind::KprobeEvents => 2,
            Kind::KprobeProfile => 3,
            Kind::Functions => 4,
            Kind::AvailableEvents => 5,
            Kind::Trace => 6,
            Kind::TracingOn => 7,
            Kind::CurrentTracer => 8,
            Kind::AvailableTracers => 9,
            Kind::Events => 10,
            Kind::EventsEnable => 11,
            Kind::Group(g) => 0x1000_0000 | name_hash(&[g]),
            Kind::GroupEnable(g) => 0x1000_0000 | name_hash(&[g]) | 1,
            Kind::Event(g, e) => 0x2000_0000 | name_hash(&[g, e]),
            Kind::EventEnable(g, e) => 0x2000_0000 | name_hash(&[g, e]) | 1,
            Kind::EventId(g, e) => 0x2000_0000 | name_hash(&[g, e]) | 2,
            Kind::EventFormat(g, e) => 0x2000_0000 | name_hash(&[g, e]) | 3,
        }
    }

    fn mode(&self) -> u16 {
        match self.kind {
            _ if self.is_dir() => 0o750,
            Kind::KprobeProfile
            | Kind::Functions
            | Kind::AvailableEvents
            | Kind::AvailableTracers
            | Kind::EventId(..)
            | Kind::EventFormat(..) => 0o440,
            _ => 0o640,
        }
    }

    /// The directory's entries, `.` and `..` aside.
    fn names(&self) -> Vec<String> {
        match &self.kind {
            Kind::Root => ROOT_FILES.iter().map(|s| String::from(*s)).collect(),
            Kind::Events => {
                let mut v = vec![String::from("enable")];
                v.extend(kprobe::groups());
                v
            }
            Kind::Group(g) => {
                let mut v = vec![String::from("enable")];
                v.extend(kprobe::events_of(g));
                v
            }
            Kind::Event(..) => EVENT_FILES.iter().map(|s| String::from(*s)).collect(),
            _ => Vec::new(),
        }
    }

    /// What reading the file gives.
    fn text(&self) -> Result<String> {
        Ok(match &self.kind {
            Kind::KprobeEvents => kprobe::events_text(),
            Kind::KprobeProfile => kprobe::profile_text(),
            Kind::Functions => kprobe::functions_text(),
            Kind::AvailableEvents => kprobe::available_events_text(),
            Kind::Trace => kprobe::trace_text(comm_of, kernel_hal::cpu::cpu_count() as usize),
            Kind::TracingOn => String::from(kprobe::tracing_on_text()),
            Kind::CurrentTracer | Kind::AvailableTracers => String::from("nop\n"),
            Kind::EventsEnable => String::from(kprobe::enabled_text(Scope::All)),
            Kind::GroupEnable(g) => String::from(kprobe::enabled_text(Scope::Group(g))),
            Kind::EventEnable(g, e) => String::from(kprobe::enabled_text(Scope::Event(g, e))),
            Kind::EventId(g, e) => {
                format!("{}\n", kprobe::id_of(g, e).ok_or(FsError::EntryNotFound)?)
            }
            Kind::EventFormat(g, e) => kprobe::format_text(g, e).ok_or(FsError::EntryNotFound)?,
            _ => return Err(FsError::IsDir),
        })
    }
}

/// The name of process `pid`, as the trace shows a task by
/// (`TASK_COMM_LEN`: the file's name, 15 bytes at most).
fn comm_of(pid: u64) -> Option<String> {
    use zircon_object::object::KernelObject;
    let name = crate::process::find_process(pid as _)?.try_name()?;
    let base = name.rsplit('/').next().unwrap_or("");
    Some(base.chars().take(15).collect())
}

fn lx(e: crate::error::LxError) -> FsError {
    use crate::error::LxError;
    match e {
        LxError::ENOENT => FsError::EntryNotFound,
        LxError::EEXIST => FsError::EntryExist,
        LxError::EBUSY => FsError::Busy,
        LxError::ENOMEM => FsError::NoMemory,
        LxError::ENOSPC => FsError::NoDeviceSpace,
        _ => FsError::InvalidParam,
    }
}

impl INode for TraceNode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        if self.is_dir() {
            return Err(FsError::IsDir);
        }
        let text = self.text()?;
        let bytes = text.as_bytes();
        if offset >= bytes.len() {
            return Ok(0);
        }
        let len = (bytes.len() - offset).min(buf.len());
        buf[..len].copy_from_slice(&bytes[offset..offset + len]);
        Ok(len)
    }

    fn seq_text(&self) -> Option<Result<Vec<u8>>> {
        if self.is_dir() {
            return None;
        }
        Some(self.text().map(String::into_bytes))
    }

    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize> {
        let text = core::str::from_utf8(buf).map_err(|_| FsError::InvalidParam)?;
        match &self.kind {
            Kind::KprobeEvents => kprobe::write_events(text).map_err(lx)?,
            Kind::Trace => kprobe::clear_trace(),
            Kind::TracingOn => kprobe::set_tracing_on(text).map_err(lx)?,
            Kind::CurrentTracer => {
                if text.trim() != "nop" {
                    return Err(FsError::InvalidParam);
                }
            }
            Kind::EventsEnable => kprobe::set_enabled(Scope::All, text).map_err(lx)?,
            Kind::GroupEnable(g) => kprobe::set_enabled(Scope::Group(g), text).map_err(lx)?,
            Kind::EventEnable(g, e) => kprobe::set_enabled(Scope::Event(g, e), text).map_err(lx)?,
            _ if self.is_dir() => return Err(FsError::IsDir),
            _ => return Err(FsError::NotPermitted),
        }
        Ok(buf.len())
    }

    /// `O_TRUNC`: `kprobe_events` loses every probe, `trace` its entries;
    /// the rest have nothing to cut.
    fn resize(&self, len: usize) -> Result<()> {
        if len == 0 {
            match self.kind {
                Kind::KprobeEvents => kprobe::remove_all().map_err(lx)?,
                Kind::Trace => kprobe::clear_trace(),
                _ => {}
            }
        }
        Ok(())
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: !self.is_dir(),
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        let zero = Timespec { sec: 0, nsec: 0 };
        let dir = self.is_dir();
        Ok(Metadata {
            dev: *DEV,
            inode: self.inode_number(),
            size: 0,
            blk_size: 0,
            blocks: 0,
            atime: zero,
            mtime: zero,
            ctime: zero,
            type_: if dir { FileType::Dir } else { FileType::File },
            mode: self.mode(),
            nlinks: if dir { 2 } else { 1 },
            uid: 0,
            gid: 0,
            rdev: 0,
        })
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        let up = || -> Result<Arc<dyn INode>> {
            Ok(node(match &self.kind {
                Kind::Root => return crate::fs::sysfs::kernel_dir(),
                Kind::Events => Kind::Root,
                Kind::Group(_) => Kind::Events,
                Kind::Event(g, _) => Kind::Group(g.clone()),
                _ => return Err(FsError::NotDir),
            }))
        };
        if !self.is_dir() {
            return Err(FsError::NotDir);
        }
        match name {
            "." => return Ok(node(self.kind.clone())),
            ".." => return up(),
            _ => {}
        }
        let kind = match &self.kind {
            Kind::Root => match name {
                "kprobe_events" => Kind::KprobeEvents,
                "kprobe_profile" => Kind::KprobeProfile,
                "available_filter_functions" => Kind::Functions,
                "available_events" => Kind::AvailableEvents,
                "trace" => Kind::Trace,
                "tracing_on" => Kind::TracingOn,
                "current_tracer" => Kind::CurrentTracer,
                "available_tracers" => Kind::AvailableTracers,
                "events" => Kind::Events,
                _ => return Err(FsError::EntryNotFound),
            },
            Kind::Events => match name {
                "enable" => Kind::EventsEnable,
                g if kprobe::groups().iter().any(|x| x == g) => Kind::Group(String::from(g)),
                _ => return Err(FsError::EntryNotFound),
            },
            Kind::Group(g) => match name {
                "enable" => Kind::GroupEnable(g.clone()),
                e if kprobe::id_of(g, e).is_some() => Kind::Event(g.clone(), String::from(e)),
                _ => return Err(FsError::EntryNotFound),
            },
            Kind::Event(g, e) => {
                if kprobe::id_of(g, e).is_none() {
                    return Err(FsError::EntryNotFound);
                }
                match name {
                    "enable" => Kind::EventEnable(g.clone(), e.clone()),
                    "id" => Kind::EventId(g.clone(), e.clone()),
                    "format" => Kind::EventFormat(g.clone(), e.clone()),
                    _ => return Err(FsError::EntryNotFound),
                }
            }
            _ => return Err(FsError::NotDir),
        };
        Ok(node(kind))
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        if !self.is_dir() {
            return Err(FsError::NotDir);
        }
        match id {
            0 => Ok(String::from(".")),
            1 => Ok(String::from("..")),
            i => self
                .names()
                .into_iter()
                .nth(i - 2)
                .ok_or(FsError::EntryNotFound),
        }
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        trace_fs()
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn walk(path: &str) -> Result<Arc<dyn INode>> {
        let mut at = root();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            at = at.find(part)?;
        }
        Ok(at)
    }

    fn read(path: &str) -> String {
        let n = walk(path).unwrap();
        String::from_utf8(n.seq_text().unwrap().unwrap()).unwrap()
    }

    fn write(path: &str, text: &str) -> Result<usize> {
        walk(path)?.write_at(0, text.as_bytes())
    }

    /// What LTP `fanotify25` does to tracefs, file by file, with the event
    /// directory appearing and going with the probe.
    #[test]
    fn ltp_fanotify25_sequence() {
        let _g = kprobe::TEST_SERIAL.lock();
        let ev = "events/kprobes/tfs_oom_kill_process_0";
        assert!(walk(ev).is_err());
        write("kprobe_events", "p:tfs_oom_kill_process_0 oom_kill_process").unwrap();
        assert!(read("kprobe_events").contains("p:kprobes/tfs_oom_kill_process_0 oom_kill_process"));
        assert_eq!(read(&format!("{ev}/enable")), "0\n");
        write(&format!("{ev}/enable"), "1").unwrap();
        assert!(kprobe::OOM_KILL_PROCESS.is_armed());
        assert_eq!(
            write("kprobe_events", "-:tfs_oom_kill_process_0").unwrap_err(),
            FsError::Busy
        );
        write(&format!("{ev}/enable"), "0").unwrap();
        write("kprobe_events", "-:tfs_oom_kill_process_0").unwrap();
        assert!(walk(ev).is_err());
    }

    #[test]
    fn statfs_says_tracefs_and_modes_are_roots() {
        assert_eq!(trace_fs().info().ftype, TRACEFS_MAGIC);
        let m = walk("kprobe_events").unwrap().metadata().unwrap();
        assert_eq!((m.mode, m.uid, m.type_), (0o640, 0, FileType::File));
        let m = walk("events").unwrap().metadata().unwrap();
        assert_eq!((m.mode, m.type_), (0o750, FileType::Dir));
        assert!(is_tracefs_dev(m.dev));
        assert_eq!(
            walk("kprobe_profile").unwrap().metadata().unwrap().mode,
            0o440
        );
    }

    #[test]
    fn root_lists_its_files_and_functions_lists_the_probe_points() {
        let _g = kprobe::TEST_SERIAL.lock();
        let r = root();
        let names: Vec<String> = (0..).map_while(|i| r.get_entry(i).ok()).collect();
        assert!(names.contains(&String::from("kprobe_events")));
        assert!(names.contains(&String::from("events")));
        let f = read("available_filter_functions");
        assert!(f.lines().any(|l| l == "oom_kill_process"));
        assert_eq!(read("current_tracer"), "nop\n");
        assert_eq!(
            write("current_tracer", "function").unwrap_err(),
            FsError::InvalidParam
        );
        assert!(read("trace").starts_with("# tracer: nop\n"));
    }
}
