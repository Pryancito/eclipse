//! The `/proc` files Linux has with `CONFIG_CHECKPOINT_RESTORE`, which CRIU
//! and the tests of that option read: `/proc/<pid>/timers`,
//! `/proc/<pid>/map_files/` and `/proc/<pid>/task/<tid>/children`.
//!
//! A writable `/proc/sys/kernel/ns_last_pid` is the other half of that
//! option and is not here: in the machine's PID namespace a pid is a KoID,
//! and KoIDs are never handed out again, so the write could not be honoured.

use super::*;
use crate::process::{CAP_LAST_CAP, CAP_SYS_ADMIN};
use core::sync::atomic::{AtomicUsize, Ordering};
use rcore_fs::vfs::Walked;
use zircon_object::object::KoID;

/// `timers`' slot among its process's inode numbers (see `pid_inode`).
pub(super) const PID_TIMERS_SLOT: usize = 45;
/// `map_files`' slot.
pub(super) const PID_MAP_FILES_SLOT: usize = 38;
/// `children`'s slot among its thread's inode numbers (see `tid_inode`).
pub(super) const TID_CHILDREN_SLOT: usize = 5;

/// `CAP_CHECKPOINT_RESTORE`, the last capability.
const CAP_CHECKPOINT_RESTORE: u32 = CAP_LAST_CAP;

/// A POSIX timer as `/proc/<pid>/timers` shows it. The timers are the
/// syscall layer's, which hands them over through
/// [`register_timers_reporter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimerShown {
    /// The timer id `timer_create` wrote.
    pub id: usize,
    /// The signal it sends (0 for `SIGEV_NONE`).
    pub signo: usize,
    /// `sigev_value`.
    pub value: usize,
    /// `sigev_notify`.
    pub notify: i32,
    /// The process, or with `SIGEV_THREAD_ID` the thread, it notifies.
    pub target: KoID,
    /// The clock it was made on.
    pub clockid: i32,
}

/// What lists a process's timers.
type TimersOf = fn(KoID) -> Vec<TimerShown>;

lazy_static! {
    static ref TIMERS_OF: lock::Mutex<Option<TimersOf>> = lock::Mutex::new(None);
}

/// Where `/proc/<pid>/timers` gets a process's timers from.
pub fn register_timers_reporter(report: fn(KoID) -> Vec<TimerShown>) {
    *TIMERS_OF.lock() = Some(report);
}

/// `/proc/<pid>/timers` of `proc`.
pub(super) fn timers_text(proc: &Process) -> String {
    let report = *TIMERS_OF.lock();
    report.map_or_else(String::new, |r| timers_lines(&r(proc.id())))
}

/// `show_timer`, one block per timer.
fn timers_lines(timers: &[TimerShown]) -> String {
    const SIGEV_THREAD_ID: i32 = 4;
    let mut s = String::new();
    for t in timers {
        let how = match t.notify & !SIGEV_THREAD_ID {
            0 => "signal",
            1 => "none",
            2 => "thread",
            _ => "?",
        };
        let whom = if t.notify & SIGEV_THREAD_ID != 0 {
            "tid"
        } else {
            "pid"
        };
        let _ = write!(
            s,
            "ID: {}\nsignal: {}/{:016x}\nnotify: {}/{}.{}\nClockID: {}\n",
            t.id, t.signo, t.value, how, whom, t.target, t.clockid
        );
    }
    s
}

/// `/proc/<pid>/task/<tid>/children`: the pids of the children `thread`
/// forked, each followed by a space, and no newline (`children_seq_show`).
pub(super) fn children_text(proc: &Process, thread: &Thread) -> String {
    let mut s = String::new();
    if let Some(lp) = proc.try_linux() {
        for pid in lp.children_forked_by(thread.id()) {
            let _ = write!(s, "{} ", pid);
        }
    }
    s
}

/// `/proc/<pid>/map_files`: a link per mapping of a file, named by its
/// address range (`%lx-%lx`), to that file.
pub(super) struct MapFilesDir {
    pid: u64,
}

/// A mapped file: where, and its path.
struct Mapped {
    start: usize,
    end: usize,
    path: String,
    writable: bool,
}

impl MapFilesDir {
    pub(super) fn new(pid: u64) -> Self {
        MapFilesDir { pid }
    }

    fn process(&self) -> Result<Arc<Process>> {
        crate::process::find_task(self.pid as _).ok_or(FsError::EntryNotFound)
    }

    /// The process's file mappings, in address order; none for a zombie,
    /// which has no `mm`.
    fn mapped(proc: &Arc<Process>) -> Result<Vec<Mapped>> {
        use zircon_object::vm::MMUFlags;
        if let Status::Exited(_) = proc.status() {
            return Ok(Vec::new());
        }
        let rows = proc.vmar().try_mappings_dump().ok_or(FsError::NoMemory)?;
        Ok(rows
            .into_iter()
            .filter(|m| m.name.starts_with('/'))
            .map(|m| Mapped {
                start: m.start,
                end: m.end,
                writable: m.shared && m.flags.contains(MMUFlags::WRITE),
                path: m.name.clone(),
            })
            .collect())
    }

    /// `proc_map_files_lookup`: `CAP_SYS_ADMIN` or `CAP_CHECKPOINT_RESTORE`
    /// over the machine (`checkpoint_restore_ns_capable(&init_user_ns)`).
    /// No caller is the kernel itself.
    fn may_follow() -> bool {
        current_process()
            .and_then(|p| p.try_linux().map(|lp| lp.credentials()))
            .is_none_or(|c| c.capable(CAP_SYS_ADMIN) || c.capable(CAP_CHECKPOINT_RESTORE))
    }
}

/// `%lx-%lx` read back (`dname_to_vma_addr`): plain lowercase hex, no
/// leading zeros, no `0x`.
fn parse_range(name: &str) -> Option<(usize, usize)> {
    let (a, b) = name.split_once('-')?;
    let hex = |t: &str| {
        let ok = !t.is_empty()
            && !(t.len() > 1 && t.starts_with('0'))
            && t.bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c));
        ok.then(|| usize::from_str_radix(t, 16).ok()).flatten()
    };
    Some((hex(a)?, hex(b)?))
}

impl INode for MapFilesDir {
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

    /// `S_IRUSR|S_IXUSR`, the process's.
    fn metadata(&self) -> Result<Metadata> {
        let proc = self.process()?;
        let mut m = dir_metadata(pid_inode(self.pid, PID_MAP_FILES_SLOT), 0);
        m.mode = 0o500;
        Ok(owner::of(&proc, m))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::procfs::proc_fs()
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => return Ok(Arc::new(MapFilesDir { pid: self.pid })),
            ".." => return Ok(pid_dir_inode(self.pid)),
            _ => {}
        }
        if !Self::may_follow() {
            return Err(FsError::NotPermitted);
        }
        let proc = self.process()?;
        check_innards_of(&proc)?;
        let (start, end) = parse_range(name).ok_or(FsError::EntryNotFound)?;
        let m = Self::mapped(&proc)?
            .into_iter()
            .find(|m| m.start == start && m.end == end)
            .ok_or(FsError::EntryNotFound)?;
        Ok(Arc::new(MapFileLink {
            pid: self.pid,
            path: m.path,
            mode: if m.writable { 0o600 } else { 0o400 },
            inode: next_link_inode(),
        }))
    }

    /// Listing needs only the right to look inside the process
    /// (`proc_map_files_readdir`'s `ptrace_may_access`).
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => return Ok(".".into()),
            1 => return Ok("..".into()),
            _ => {}
        }
        let proc = self.process()?;
        check_innards_of(&proc)?;
        let m = Self::mapped(&proc)?;
        let m = m.get(id - 2).ok_or(FsError::EntryNotFound)?;
        Ok(alloc::format!("{:x}-{:x}", m.start, m.end))
    }
}

/// The inode numbers of `map_files` links, one new one per link, as
/// `proc_map_files_instantiate` takes `get_next_ino()`: above every number
/// of the pid and tid ranges.
fn next_link_inode() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0x4000_0000);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// A link of `map_files`: its text the file's path, and followed, the file,
/// looked up from the process's root (`proc_map_files_get_link`, which asks
/// for the same capability again).
struct MapFileLink {
    pid: u64,
    path: String,
    mode: u16,
    inode: usize,
}

impl MapFileLink {
    fn lead(&self) -> Result<(Arc<dyn INode>, String)> {
        if !MapFilesDir::may_follow() {
            return Err(FsError::NotPermitted);
        }
        let proc = crate::process::find_task(self.pid as _).ok_or(FsError::EntryNotFound)?;
        let lp = proc.try_linux().ok_or(FsError::EntryNotFound)?;
        let root = lp.root_inode();
        let mut at = Walked {
            root: Some(root.clone()),
            ..Walked::default()
        };
        let found = root.lookup_walked(&self.path, crate::fs::FOLLOW_MAX_DEPTH, Some(&mut at))?;
        Ok((found, at.path()))
    }
}

impl INode for MapFileLink {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        slice_read_at(self.path.as_bytes(), offset, buf)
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
        let metadata = Metadata {
            mode: self.mode,
            ..link_metadata(self.inode, 64)
        };
        Ok(owner::of_pid(self.pid, metadata))
    }

    fn jump(&self) -> Option<Result<(Arc<dyn INode>, String)>> {
        Some(self.lead())
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timer_block_is_show_timer_s() {
        let t = |notify, target| TimerShown {
            id: 3,
            signo: 14,
            value: 0xab,
            notify,
            target,
            clockid: 1,
        };
        assert_eq!(
            timers_lines(&[t(0, 77), t(4, 78), t(1, 77)]),
            "ID: 3\nsignal: 14/00000000000000ab\nnotify: signal/pid.77\nClockID: 1\n\
             ID: 3\nsignal: 14/00000000000000ab\nnotify: signal/tid.78\nClockID: 1\n\
             ID: 3\nsignal: 14/00000000000000ab\nnotify: none/pid.77\nClockID: 1\n"
        );
        assert_eq!(timers_lines(&[]), "");
    }

    #[test]
    fn a_range_name_is_read_back_only_as_it_is_written() {
        assert_eq!(parse_range("400000-401000"), Some((0x40_0000, 0x40_1000)));
        assert_eq!(parse_range("0-1000"), Some((0, 0x1000)));
        for bad in [
            "",
            "-",
            "400000",
            "0400000-401000",
            "40000A-401000",
            "0x4-0x5",
            "4-",
        ] {
            assert_eq!(parse_range(bad), None, "{}", bad);
        }
    }

    /// Fixed pids live in 9_310_00x here.
    fn a_process(pid: u64) -> Arc<Process> {
        use crate::process::LinuxProcess;
        Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            pid,
            "criu",
            LinuxProcess::new(rcore_fs_ramfs::RamFS::new(), 0),
        )
        .unwrap()
    }

    #[test]
    fn children_lists_what_each_thread_forked() {
        use crate::thread::ThreadExt;
        let parent = a_process(9_310_001);
        let first = Thread::create_linux(&parent).unwrap();
        let second = Thread::create_linux(&parent).unwrap();
        let a = Process::fork_from(&parent).unwrap();
        a.linux().set_forking_thread(first.id());
        let b = Process::fork_from(&parent).unwrap();
        b.linux().set_forking_thread(second.id());
        assert_eq!(
            children_text(&parent, &first),
            alloc::format!("{} ", a.id())
        );
        assert_eq!(
            children_text(&parent, &second),
            alloc::format!("{} ", b.id())
        );
        let dir = ProcTidDirINode {
            pid: parent.id(),
            tid: first.id(),
        };
        let file = dir.find("children").unwrap();
        let mut buf = [0u8; 64];
        let n = file.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf[..n], alloc::format!("{} ", a.id()).as_bytes());
    }

    fn two_timers(owner: KoID) -> Vec<TimerShown> {
        alloc::vec![TimerShown {
            id: 1,
            signo: 14,
            value: 0,
            notify: 0,
            target: owner,
            clockid: 0,
        }]
    }

    #[test]
    fn timers_and_map_files_are_in_the_pid_directory() {
        let proc = a_process(9_310_002);
        let dir = ProcPidDirINode::new(proc.id());
        register_timers_reporter(two_timers);
        let timers = dir.find("timers").unwrap();
        let mut buf = [0u8; 256];
        let n = timers.read_at(0, &mut buf).unwrap();
        assert_eq!(
            core::str::from_utf8(&buf[..n]).unwrap(),
            alloc::format!(
                "ID: 1\nsignal: 14/0000000000000000\nnotify: signal/pid.{}\nClockID: 0\n",
                proc.id()
            )
        );
        let map_files = dir.find("map_files").unwrap();
        let m = map_files.metadata().unwrap();
        assert_eq!((m.type_, m.mode), (FileType::Dir, 0o500));
        // No file is mapped: only `.` and `..`, and no range names anything.
        assert_eq!(map_files.get_entry(1).unwrap(), "..");
        assert!(map_files.get_entry(2).is_err());
        assert!(map_files.find("1000-2000").is_err());
    }
}
