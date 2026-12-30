//! `cgroup2` (and the named `cgroup` v1 hierarchies): the files of
//! [`crate::cgroup`].
//!
//! A directory is a cgroup; `mkdir` makes one and `rmdir` takes it away.
//! Its files are made at each lookup ([`CgFile`]): a file opened keeps who
//! opened it and in which cgroup namespace (Linux checks a write to
//! `cgroup.procs` against the opener's credentials, and the nsdelegate rule
//! against the opener's namespace), and where its reader last was for
//! `poll`. Every file is born ready: `POLLPRI | POLLERR` until it is read,
//! and again after the file changes ([`crate::cgroup::Cgroup::notify`]).
//!
//! Every `cgroup2` mount shares one device number, as they share one
//! superblock on Linux; each is rooted at the cgroup namespace root of
//! whoever mounted it. Lookups here are never cached by the path cache
//! ([`is_cgroup_dev`]): a file is per open, and controller files come and
//! go.

use crate::cgroup::{self, control, Cgroup, Controllers, Notifying, CONTROLLER_NAMES};
use crate::error::LxError;
use crate::process::{Credentials, ProcessExt, CAP_DAC_OVERRIDE};
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::fmt::Write;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use lock::Mutex;
use rcore_fs::vfs::*;
use zircon_object::object::KernelObject;

/// `CGROUP2_SUPER_MAGIC`.
pub const CGROUP2_SUPER_MAGIC: u64 = 0x6367_7270;
/// `CGROUP_SUPER_MAGIC`, of a v1 hierarchy.
pub const CGROUP_SUPER_MAGIC: u64 = 0x0027_e0eb;

lazy_static::lazy_static! {
    /// The device number of every `cgroup2` mount.
    static ref V2_DEV: usize = anon_dev();
}

/// The named v1 hierarchies made so far: name to their device and root.
static V1: Mutex<BTreeMap<String, (usize, Arc<Cgroup>)>> = Mutex::new(BTreeMap::new());

/// The device numbers of v1 hierarchies, for [`is_cgroup_dev`].
static V1_DEVS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// Whether a cgroup filesystem was ever mounted.
static ANY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Whether a cgroup filesystem was ever mounted: until then the path cache
/// asks nothing more.
pub fn any_mounted() -> bool {
    ANY.load(Ordering::Relaxed)
}

/// Whether `dev` is a cgroup filesystem's: the path cache keeps nothing
/// found there.
pub fn is_cgroup_dev(dev: usize) -> bool {
    dev == *V2_DEV || V1_DEVS.lock().contains(&dev)
}

/// One mount of a hierarchy.
pub struct CgroupFs {
    root: Arc<Cgroup>,
    dev: usize,
    v1: bool,
    /// Open files and directories other than the root: a mount with any is
    /// busy for a plain `umount`.
    live: AtomicUsize,
    /// `umount` took it off its tree.
    detached: core::sync::atomic::AtomicBool,
    self_ref: Weak<CgroupFs>,
}

impl CgroupFs {
    /// A `cgroup2` mount whose root is `root`.
    pub fn new_v2(root: Arc<Cgroup>) -> Arc<Self> {
        ANY.store(true, Ordering::Relaxed);
        Arc::new_cyclic(|me| CgroupFs {
            root,
            dev: *V2_DEV,
            v1: false,
            live: AtomicUsize::new(0),
            detached: Default::default(),
            self_ref: me.clone(),
        })
    }

    /// A mount of the named v1 hierarchy `name`, made if `create` allows
    /// (`EPERM` for one that does not exist otherwise).
    pub fn new_v1(name: &str, create: bool) -> Result<Arc<Self>> {
        ANY.store(true, Ordering::Relaxed);
        let (dev, root) = {
            let mut table = V1.lock();
            match table.get(name) {
                Some(found) => found.clone(),
                None if !create => return Err(FsError::NotPermitted),
                None => {
                    let dev = anon_dev();
                    let root = cgroup::detached_root();
                    V1_DEVS.lock().push(dev);
                    table.insert(String::from(name), (dev, root.clone()));
                    (dev, root)
                }
            }
        };
        Ok(Arc::new_cyclic(|me| CgroupFs {
            root,
            dev,
            v1: true,
            live: AtomicUsize::new(0),
            detached: Default::default(),
            self_ref: me.clone(),
        }))
    }

    /// `umount` took it off its tree.
    pub fn mark_detached(&self) {
        self.detached.store(true, Ordering::Release);
    }

    /// Whether `umount` took it off its tree.
    pub fn is_detached(&self) -> bool {
        self.detached.load(Ordering::Acquire)
    }

    /// Whether files or directories of it are open.
    pub fn busy(&self) -> bool {
        self.live.load(Ordering::Acquire) != 0
    }

    fn me(&self) -> Arc<CgroupFs> {
        self.self_ref.upgrade().unwrap()
    }

    fn dir(&self, cg: Arc<Cgroup>) -> Arc<CgDir> {
        let counted = !Arc::ptr_eq(&cg, &self.root);
        if counted {
            self.live.fetch_add(1, Ordering::AcqRel);
        }
        Arc::new(CgDir {
            fs: self.me(),
            cg,
            counted,
        })
    }
}

impl FileSystem for CgroupFs {
    fn sync(&self) -> Result<()> {
        Ok(())
    }

    fn root_inode(&self) -> Arc<dyn INode> {
        self.dir(self.root.clone())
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
            ftype: if self.v1 {
                CGROUP_SUPER_MAGIC
            } else {
                CGROUP2_SUPER_MAGIC
            },
        }
    }

    fn as_any_ref(&self) -> Option<&dyn Any> {
        Some(self)
    }
}

/// Where a file is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Everywhere,
    NotRoot,
}

/// One kind of interface file.
struct Def {
    name: &'static str,
    mode: u16,
    place: Place,
    /// The controller it belongs to; `None` for the core files.
    ctl: Option<Controllers>,
    notify: Option<Notifying>,
    /// `CFTYPE_NS_DELEGATABLE`.
    delegatable: bool,
}

const fn def(name: &'static str, mode: u16, place: Place, ctl: Option<Controllers>) -> Def {
    Def {
        name,
        mode,
        place,
        ctl,
        notify: None,
        delegatable: false,
    }
}

use Place::*;

const CPUSET: Option<Controllers> = Some(Controllers::CPUSET);
const CPU: Option<Controllers> = Some(Controllers::CPU);
const MEMORY: Option<Controllers> = Some(Controllers::MEMORY);
const PIDS: Option<Controllers> = Some(Controllers::PIDS);

/// Every v2 file, in the order a listing shows them.
static FILES: [Def; 35] = [
    Def {
        delegatable: true,
        ..def("cgroup.procs", 0o644, Everywhere, None)
    },
    Def {
        delegatable: true,
        ..def("cgroup.threads", 0o644, Everywhere, None)
    },
    def("cgroup.controllers", 0o444, Everywhere, None),
    Def {
        delegatable: true,
        ..def("cgroup.subtree_control", 0o644, Everywhere, None)
    },
    def("cgroup.max.descendants", 0o644, Everywhere, None),
    def("cgroup.max.depth", 0o644, Everywhere, None),
    def("cgroup.stat", 0o444, Everywhere, None),
    Def {
        notify: Some(Notifying::Events),
        ..def("cgroup.events", 0o444, NotRoot, None)
    },
    def("cgroup.type", 0o644, NotRoot, None),
    def("cgroup.freeze", 0o644, NotRoot, None),
    def("cgroup.kill", 0o200, NotRoot, None),
    def("cpu.stat", 0o444, Everywhere, None),
    def("cpuset.cpus", 0o644, NotRoot, CPUSET),
    def("cpuset.mems", 0o644, NotRoot, CPUSET),
    def("cpuset.cpus.effective", 0o444, NotRoot, CPUSET),
    def("cpuset.mems.effective", 0o444, NotRoot, CPUSET),
    def("cpu.max", 0o644, NotRoot, CPU),
    def("cpu.max.burst", 0o644, NotRoot, CPU),
    def("cpu.weight", 0o644, NotRoot, CPU),
    def("cpu.weight.nice", 0o644, NotRoot, CPU),
    def("cpu.idle", 0o644, NotRoot, CPU),
    def("memory.current", 0o444, NotRoot, MEMORY),
    def("memory.min", 0o644, NotRoot, MEMORY),
    def("memory.low", 0o644, NotRoot, MEMORY),
    def("memory.high", 0o644, NotRoot, MEMORY),
    def("memory.max", 0o644, NotRoot, MEMORY),
    def("memory.peak", 0o444, NotRoot, MEMORY),
    Def {
        notify: Some(Notifying::MemoryEvents),
        ..def("memory.events", 0o444, NotRoot, MEMORY)
    },
    Def {
        delegatable: true,
        ..def("memory.oom.group", 0o644, NotRoot, MEMORY)
    },
    def("memory.stat", 0o444, NotRoot, MEMORY),
    def("pids.max", 0o644, NotRoot, PIDS),
    def("pids.current", 0o444, NotRoot, PIDS),
    def("pids.peak", 0o444, NotRoot, PIDS),
    Def {
        notify: Some(Notifying::PidsEvents),
        ..def("pids.events", 0o444, NotRoot, PIDS)
    },
    Def {
        notify: Some(Notifying::PidsEventsLocal),
        ..def("pids.events.local", 0o444, NotRoot, PIDS)
    },
];

/// The files of a v1 hierarchy (one with no controllers).
static V1_FILES: [Def; 4] = [
    def("cgroup.procs", 0o644, Everywhere, None),
    def("tasks", 0o644, Everywhere, None),
    def("notify_on_release", 0o644, Everywhere, None),
    def("cgroup.clone_children", 0o644, Everywhere, None),
];

impl CgroupFs {
    fn files(&self) -> &'static [Def] {
        if self.v1 {
            &V1_FILES
        } else {
            &FILES
        }
    }

    /// Whether file `d` is in `cg` now.
    fn shows(&self, cg: &Cgroup, d: &Def) -> bool {
        if self.v1 {
            return true;
        }
        if d.place == NotRoot && cg.is_root() {
            return false;
        }
        match d.ctl {
            None => true,
            Some(c) => cg.controllers().contains(c),
        }
    }
}

/// The mode and owner file `d` of `cg` has.
fn file_attr(cg: &Cgroup, d: &Def) -> cgroup::Attr {
    let st = cg.st.lock();
    if let Some(a) = st.file_attrs.get(d.name) {
        return *a;
    }
    let slot = d
        .ctl
        .and_then(|c| CONTROLLER_NAMES.iter().position(|(x, _)| *x == c))
        .map_or(0, |i| i + 1);
    let (uid, gid) = st.owners[slot];
    cgroup::Attr {
        mode: d.mode,
        uid,
        gid,
    }
}

fn zero() -> Timespec {
    Timespec { sec: 0, nsec: 0 }
}

/// An errno of the cgroup core, as the VFS carries it.
fn fs_err(e: LxError) -> FsError {
    match e {
        LxError::EINVAL => FsError::InvalidParam,
        LxError::ERANGE => FsError::OutOfRange,
        LxError::ENOENT => FsError::EntryNotFound,
        LxError::EEXIST => FsError::EntryExist,
        LxError::EBUSY => FsError::Busy,
        LxError::EACCES => FsError::NoPermission,
        LxError::EPERM => FsError::NotPermitted,
        LxError::ENODEV => FsError::NoDevice,
        LxError::ESRCH => FsError::NoSuchProcess,
        LxError::EAGAIN => FsError::Again,
        LxError::ENOMEM => FsError::NoMemory,
        LxError::ENOSPC => FsError::NoDeviceSpace,
        LxError::EOPNOTSUPP => FsError::OpNotSupported,
        _ => FsError::InvalidParam,
    }
}

/// A cgroup's directory.
pub struct CgDir {
    fs: Arc<CgroupFs>,
    cg: Arc<Cgroup>,
    counted: bool,
}

impl Drop for CgDir {
    fn drop(&mut self) {
        if self.counted {
            self.fs.live.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl CgDir {
    /// The cgroup it is (`CLONE_INTO_CGROUP`), if it is a `cgroup2` one.
    pub fn cgroup(&self) -> Option<Arc<Cgroup>> {
        (!self.fs.v1).then(|| self.cg.clone())
    }

    fn names(&self) -> Vec<String> {
        let mut out = alloc::vec![String::from("."), String::from("..")];
        if self.cg.is_removed() {
            return out;
        }
        for d in self.fs.files() {
            if self.fs.shows(&self.cg, d) {
                out.push(String::from(d.name));
            }
        }
        out.extend(self.cg.st.lock().children.keys().cloned());
        out
    }
}

impl INode for CgDir {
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
        let st = self.cg.st.lock();
        Ok(Metadata {
            dev: self.fs.dev,
            inode: (self.cg.id as usize) << 8,
            size: 0,
            blk_size: 4096,
            blocks: 0,
            atime: zero(),
            mtime: zero(),
            ctime: zero(),
            type_: FileType::Dir,
            mode: st.dir.mode,
            nlinks: 2 + st.children.len(),
            uid: st.dir.uid as usize,
            gid: st.dir.gid as usize,
            rdev: 0,
        })
    }

    fn set_metadata(&self, m: &Metadata) -> Result<()> {
        let mut st = self.cg.st.lock();
        st.dir = cgroup::Attr {
            mode: m.mode & 0o7777,
            uid: m.uid as u32,
            gid: m.gid as u32,
        };
        Ok(())
    }

    fn create(&self, name: &str, type_: FileType, mode: u32) -> Result<Arc<dyn INode>> {
        if self.cg.is_removed() {
            return Err(FsError::EntryNotFound);
        }
        if type_ != FileType::Dir || self.fs.v1 {
            return Err(FsError::NotPermitted);
        }
        if self.fs.files().iter().any(|d| d.name == name) {
            return Err(FsError::EntryExist);
        }
        let owner = cgroup::current_fs_ids();
        let child = self.cg.mkdir(name, mode as u16, owner).map_err(fs_err)?;
        Ok(self.fs.dir(child))
    }

    fn unlink(&self, name: &str) -> Result<()> {
        if self.cg.child(name).is_some() {
            return self.cg.rmdir(name).map_err(fs_err);
        }
        if self.fs.files().iter().any(|d| d.name == name) {
            return Err(FsError::NotPermitted);
        }
        Err(FsError::EntryNotFound)
    }

    fn move_(&self, _old: &str, _target: &Arc<dyn INode>, _new: &str) -> Result<()> {
        Err(FsError::NotPermitted)
    }

    fn link(&self, _name: &str, _other: &Arc<dyn INode>) -> Result<()> {
        Err(FsError::NotPermitted)
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." | "" => return Ok(self.fs.dir(self.cg.clone())),
            ".." => {
                let up = if Arc::ptr_eq(&self.cg, &self.fs.root) {
                    self.cg.clone()
                } else {
                    self.cg.parent.clone().unwrap_or_else(|| self.cg.clone())
                };
                return Ok(self.fs.dir(up));
            }
            _ => {}
        }
        if self.cg.is_removed() {
            return Err(FsError::EntryNotFound);
        }
        if let Some(child) = self.cg.child(name) {
            return Ok(self.fs.dir(child));
        }
        let files = self.fs.files();
        let idx = files
            .iter()
            .position(|d| d.name == name)
            .filter(|i| self.fs.shows(&self.cg, &files[*i]))
            .ok_or(FsError::EntryNotFound)?;
        self.fs.live.fetch_add(1, Ordering::AcqRel);
        let creds =
            crate::cgroup::current_process().and_then(|p| Some(p.try_linux()?.credentials()));
        Ok(Arc::new(CgFile {
            fs: self.fs.clone(),
            cg: self.cg.clone(),
            idx,
            creds,
            ns: cgroup::ns::current_inum(),
            seen: AtomicU64::new(u64::MAX),
        }))
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        self.names()
            .into_iter()
            .nth(id)
            .ok_or(FsError::EntryNotFound)
    }

    fn xattr(&self, call: XattrCall<'_>) -> Option<Result<XattrOut>> {
        let mut st = self.cg.st.lock();
        Some(match call {
            XattrCall::Get(name) => st
                .xattrs
                .get(name)
                .map(|v| XattrOut::Value(v.clone()))
                .ok_or(FsError::EntryNotFound),
            XattrCall::List => {
                let mut out = Vec::new();
                for n in st.xattrs.keys() {
                    out.extend_from_slice(n.as_bytes());
                    out.push(0);
                }
                Ok(XattrOut::Names(out))
            }
            XattrCall::Set { name, value, flags } => {
                let had = st.xattrs.contains_key(name);
                if had && flags & 1 != 0 {
                    return Some(Err(FsError::EntryExist));
                }
                if !had && flags & 2 != 0 {
                    return Some(Err(FsError::EntryNotFound));
                }
                st.xattrs.insert(String::from(name), value.to_vec());
                Ok(XattrOut::Done)
            }
            XattrCall::Remove(name) => st
                .xattrs
                .remove(name)
                .map(|_| XattrOut::Done)
                .ok_or(FsError::EntryNotFound),
        })
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        self.fs.clone()
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

/// One open of an interface file.
pub struct CgFile {
    fs: Arc<CgroupFs>,
    cg: Arc<Cgroup>,
    idx: usize,
    /// Who opened it.
    creds: Option<Credentials>,
    /// The cgroup namespace it was opened in.
    ns: u64,
    /// The change count of its file its reader last saw; `u64::MAX` before
    /// the first read, so that a new file polls ready.
    seen: AtomicU64,
}

impl Drop for CgFile {
    fn drop(&mut self) {
        self.fs.live.fetch_sub(1, Ordering::AcqRel);
    }
}

impl CgFile {
    fn def(&self) -> &'static Def {
        &self.fs.files()[self.idx]
    }

    fn seq_now(&self) -> u64 {
        self.def().notify.map_or(0, |n| self.cg.seq(n))
    }

    /// Whether the file changed since its reader last read it.
    pub fn pending(&self) -> bool {
        if self.def().notify == Some(Notifying::Events) {
            self.cg.refresh_events();
        }
        self.seen.load(Ordering::Acquire) != self.seq_now()
    }

    /// Still a file of a cgroup there (`ENODEV` past an `rmdir`, or once its
    /// controller is taken away).
    fn check(&self) -> Result<()> {
        if self.cg.is_removed() || !self.fs.shows(&self.cg, self.def()) {
            return Err(FsError::NoDevice);
        }
        Ok(())
    }

    fn text(&self) -> String {
        let cg = &self.cg;
        let name = self.def().name;
        if self.fs.v1 {
            return match name {
                "cgroup.procs" | "tasks" => pid_list(cg),
                _ => String::from("0\n"),
            };
        }
        match name {
            "cgroup.procs" | "cgroup.threads" => pid_list(cg),
            "cgroup.controllers" => mask(cg.controllers().names()),
            "cgroup.subtree_control" => mask(cg.st.lock().subtree_control.names()),
            "cgroup.max.descendants" => control::show_max(cg.st.lock().max_descendants),
            "cgroup.max.depth" => control::show_max(cg.st.lock().max_depth),
            "cgroup.stat" => format!(
                "nr_descendants {}\nnr_dying_descendants 0\n",
                cg.nr_descendants()
            ),
            "cgroup.events" => {
                cg.refresh_events();
                let (populated, frozen) = cg.st.lock().shown;
                format!("populated {}\nfrozen {}\n", populated as u8, frozen as u8)
            }
            "cgroup.type" => String::from("domain\n"),
            "cgroup.freeze" => format!("{}\n", cg.st.lock().freeze as u8),
            "cpu.stat" => {
                let (user, system) = cg.cpu_usage();
                let mut out = format!(
                    "usage_usec {}\nuser_usec {}\nsystem_usec {}\n",
                    (user + system) / 1000,
                    user / 1000,
                    system / 1000
                );
                if cg.controllers().contains(Controllers::CPU) && !cg.is_root() {
                    out.push_str("nr_periods 0\nnr_throttled 0\nthrottled_usec 0\nnr_bursts 0\nburst_usec 0\n");
                }
                out
            }
            "cpuset.cpus" => line(cg.st.lock().cpuset.0.clone().unwrap_or_default()),
            "cpuset.mems" => line(cg.st.lock().cpuset.1.clone().unwrap_or_default()),
            "cpuset.cpus.effective" => line(cpu_range(kernel_hal::cpu::cpu_count() as usize)),
            "cpuset.mems.effective" => String::from("0\n"),
            "cpu.max" => {
                let (quota, period) = cg.st.lock().cpu.max;
                match quota {
                    None => format!("max {}\n", period),
                    Some(q) => format!("{} {}\n", q, period),
                }
            }
            "cpu.max.burst" => format!("{}\n", cg.st.lock().cpu.burst),
            "cpu.weight" => format!("{}\n", cg.st.lock().cpu.weight),
            "cpu.weight.nice" => format!("{}\n", weight_to_nice(cg.st.lock().cpu.weight)),
            "cpu.idle" => format!("{}\n", cg.st.lock().cpu.idle as u8),
            "memory.current" => format!("{}\n", cg.memory_current()),
            "memory.min" => format!("{}\n", cg.st.lock().memory.min),
            "memory.low" => format!("{}\n", cg.st.lock().memory.low),
            "memory.high" => control::show_max(cg.st.lock().memory.high),
            "memory.max" => control::show_max(cg.st.lock().memory.max),
            "memory.peak" => {
                cg.memory_current();
                format!("{}\n", cg.st.lock().memory.peak)
            }
            "memory.events" => {
                String::from("low 0\nhigh 0\nmax 0\noom 0\noom_kill 0\noom_group_kill 0\n")
            }
            "memory.oom.group" => format!("{}\n", cg.st.lock().memory.oom_group as u8),
            "memory.stat" => format!("anon {}\nfile 0\nkernel 0\nshmem 0\n", cg.memory_current()),
            "pids.max" => control::show_max(cg.st.lock().pids.max),
            "pids.current" => format!("{}\n", cg.st.lock().nr_procs),
            "pids.peak" => format!("{}\n", cg.st.lock().pids.peak),
            "pids.events" => format!("max {}\n", cg.st.lock().pids.events),
            "pids.events.local" => format!("max {}\n", cg.st.lock().pids.events_local),
            _ => String::new(),
        }
    }

    /// `cgroup_file_write`: the nsdelegate rule, then the file's own.
    fn write_text(&self, text: &str) -> core::result::Result<(), LxError> {
        let cg = &self.cg;
        let d = self.def();
        if self.fs.v1 {
            return Err(LxError::EINVAL);
        }
        if cgroup::nsdelegate()
            && !d.delegatable
            && self.ns != crate::process::CGROUP_INIT_INUM
            && Arc::ptr_eq(&cgroup::ns::root_of(self.ns), cg)
        {
            return Err(LxError::EPERM);
        }
        match d.name {
            "cgroup.procs" | "cgroup.threads" => self.write_procs(text),
            "cgroup.subtree_control" => {
                let (enable, disable) = control::parse_subtree_control(text)?;
                cgroup::set_subtree_control(cg, enable, disable)
            }
            "cgroup.max.descendants" => {
                cg.st.lock().max_descendants = control::max_or_int(text)?;
                Ok(())
            }
            "cgroup.max.depth" => {
                cg.st.lock().max_depth = control::max_or_int(text)?;
                Ok(())
            }
            "cgroup.type" => match control::strstrip(text) {
                "domain" => Ok(()),
                "threaded" => Err(LxError::EOPNOTSUPP),
                _ => Err(LxError::EINVAL),
            },
            "cgroup.freeze" => {
                let v = control::kstrtoint(control::strstrip(text))?;
                if !(0..=1).contains(&v) {
                    return Err(LxError::ERANGE);
                }
                cgroup::set_freeze(cg, v == 1);
                Ok(())
            }
            "cgroup.kill" => {
                let v = control::kstrtoint(control::strstrip(text))?;
                if v != 1 {
                    return Err(LxError::ERANGE);
                }
                cgroup::kill(cg);
                Ok(())
            }
            "cpuset.cpus" | "cpuset.mems" => {
                let count = if d.name == "cpuset.cpus" {
                    kernel_hal::cpu::cpu_count() as usize
                } else {
                    1
                };
                control::check_cpulist(text, count)?;
                let v = String::from(control::strstrip(text));
                let mut st = cg.st.lock();
                if d.name == "cpuset.cpus" {
                    st.cpuset.0 = Some(v);
                } else {
                    st.cpuset.1 = Some(v);
                }
                Ok(())
            }
            "cpu.max" => {
                let period = cg.st.lock().cpu.max.1;
                let v = control::parse_cpu_max(text, period)?;
                cg.st.lock().cpu.max = v;
                Ok(())
            }
            "cpu.max.burst" => {
                let v = control::kstrtoull(control::strstrip(text))?;
                cg.st.lock().cpu.burst = v;
                Ok(())
            }
            "cpu.weight" => {
                let v = control::kstrtoull(control::strstrip(text))?;
                if !(1..=10000).contains(&v) {
                    return Err(LxError::ERANGE);
                }
                cg.st.lock().cpu.weight = v;
                Ok(())
            }
            "cpu.weight.nice" => {
                let v = control::kstrtoll(control::strstrip(text))?;
                if !(-20..=19).contains(&v) {
                    return Err(LxError::ERANGE);
                }
                cg.st.lock().cpu.weight = nice_to_weight(v);
                Ok(())
            }
            "cpu.idle" => {
                let v = control::kstrtoll(control::strstrip(text))?;
                if !(0..=1).contains(&v) {
                    return Err(LxError::EINVAL);
                }
                cg.st.lock().cpu.idle = v == 1;
                Ok(())
            }
            "memory.max" | "memory.high" => {
                let v = control::memparse_max(text)?;
                let mut st = cg.st.lock();
                if d.name == "memory.max" {
                    st.memory.max = v;
                } else {
                    st.memory.high = v;
                }
                Ok(())
            }
            "memory.min" | "memory.low" => {
                let v = control::memparse_max(text)?.unwrap_or(u64::MAX);
                let mut st = cg.st.lock();
                if d.name == "memory.min" {
                    st.memory.min = v;
                } else {
                    st.memory.low = v;
                }
                Ok(())
            }
            "memory.oom.group" => {
                let v = control::kstrtoint(control::strstrip(text))?;
                if !(0..=1).contains(&v) {
                    return Err(LxError::EINVAL);
                }
                cg.st.lock().memory.oom_group = v == 1;
                Ok(())
            }
            "pids.max" => {
                let s = control::strstrip(text);
                let v = if s == "max" {
                    None
                } else {
                    let v = control::kstrtoll(s)?;
                    if v < 0 || v as u64 > cgroup::PIDS_MAX_LIMIT {
                        return Err(LxError::EINVAL);
                    }
                    Some(v as u64)
                };
                cg.st.lock().pids.max = v;
                Ok(())
            }
            _ => Err(LxError::EINVAL),
        }
    }

    /// `__cgroup_procs_write`.
    fn write_procs(&self, text: &str) -> core::result::Result<(), LxError> {
        let pid = control::kstrtoint(control::strstrip(text)).map_err(|_| LxError::EINVAL)?;
        if pid < 0 {
            return Err(LxError::EINVAL);
        }
        let me = cgroup::current_process().ok_or(LxError::ESRCH)?;
        let target = if pid == 0 {
            me
        } else {
            let koid = match me.try_linux() {
                Some(lp) if !lp.pid_ns().is_initial() => {
                    lp.find_vpid(pid as u32).ok_or(LxError::ESRCH)?
                }
                _ => pid as u64,
            };
            crate::process::find_task(koid).ok_or(LxError::ESRCH)?
        };
        if target.has_exited() {
            return Ok(());
        }
        let src = target
            .try_linux()
            .map(|lp| lp.cgroup_link().cgroup())
            .unwrap_or_else(cgroup::root);
        attach_permission(&src, &self.cg, self.creds.as_ref(), self.ns)?;
        cgroup::migrate(&target, &self.cg)
    }
}

/// `cgroup_attach_permissions`: write access to `cgroup.procs` of the
/// nearest common ancestor of `src` and `dst` (`EACCES`), and under
/// nsdelegate both inside the namespace `ns` (`ENOENT`).
pub fn attach_permission(
    src: &Arc<Cgroup>,
    dst: &Arc<Cgroup>,
    creds: Option<&Credentials>,
    ns: u64,
) -> core::result::Result<(), LxError> {
    let mut com = dst.clone();
    while !src.is_descendant_of(&com) {
        match com.parent.clone() {
            Some(p) => com = p,
            None => break,
        }
    }
    if let Some(creds) = creds {
        let attr = file_attr(&com, &FILES[0]);
        if !may_write(creds, attr) {
            return Err(LxError::EACCES);
        }
    }
    if cgroup::nsdelegate() && ns != crate::process::CGROUP_INIT_INUM {
        let root = cgroup::ns::root_of(ns);
        if !src.is_descendant_of(&root) || !dst.is_descendant_of(&root) {
            return Err(LxError::ENOENT);
        }
    }
    Ok(())
}

/// `inode_permission(MAY_WRITE)` of a file with `attr`, for `creds`.
fn may_write(creds: &Credentials, attr: cgroup::Attr) -> bool {
    if creds.capable(CAP_DAC_OVERRIDE) {
        return true;
    }
    let bits = if creds.fsuid == attr.uid {
        attr.mode >> 6
    } else if creds.fsgid == attr.gid || creds.groups.contains(&attr.gid) {
        attr.mode >> 3
    } else {
        attr.mode
    };
    bits & 0o2 != 0
}

/// `cgroup_print_ss_mask`: the names and a newline, nothing for none.
fn mask(s: String) -> String {
    if s.is_empty() {
        return s;
    }
    line(s)
}

fn line(s: String) -> String {
    if s.is_empty() {
        return String::from("\n");
    }
    let mut s = s;
    s.push('\n');
    s
}

/// The member pids, as the reader's PID namespace numbers them.
fn pid_list(cg: &Arc<Cgroup>) -> String {
    let reader = cgroup::current_process();
    let mut pids: Vec<usize> = cg
        .procs()
        .iter()
        .filter(|p| !p.has_exited())
        .filter_map(|p| {
            let koid = p.id();
            match reader.as_ref().and_then(|r| r.try_linux()) {
                Some(lp) if !lp.pid_ns().is_initial() => {
                    let v = lp.pid_vnr(koid);
                    (v != 0).then_some(v)
                }
                _ => Some(koid as usize),
            }
        })
        .collect();
    pids.sort_unstable();
    let mut out = String::new();
    for p in pids {
        let _ = writeln!(out, "{}", p);
    }
    out
}

fn cpu_range(count: usize) -> String {
    match count {
        0 | 1 => String::from("0"),
        n => format!("0-{}", n - 1),
    }
}

/// `sched_prio_to_weight` as `cpu.weight.nice` reads it, roughly.
fn weight_to_nice(weight: u64) -> i64 {
    let mut best = 0i64;
    let mut dist = u64::MAX;
    for nice in -20i64..=19 {
        let d = nice_to_weight(nice).abs_diff(weight);
        if d < dist {
            dist = d;
            best = nice;
        }
    }
    best
}

fn nice_to_weight(nice: i64) -> u64 {
    // 100 at nice 0, a factor of 1.25 a step, within 1..=10000.
    let mut w: u64 = 100_000;
    if nice < 0 {
        for _ in 0..(-nice) {
            w = w * 5 / 4;
        }
    } else {
        for _ in 0..nice {
            w = w * 4 / 5;
        }
    }
    (w / 1000).clamp(1, 10000)
}

impl INode for CgFile {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        self.check()?;
        self.seen.store(self.seq_now(), Ordering::Release);
        let text = self.text();
        let bytes = text.as_bytes();
        if offset >= bytes.len() {
            return Ok(0);
        }
        let n = (bytes.len() - offset).min(buf.len());
        buf[..n].copy_from_slice(&bytes[offset..offset + n]);
        Ok(n)
    }

    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize> {
        self.check()?;
        let text = core::str::from_utf8(buf).map_err(|_| FsError::InvalidParam)?;
        self.write_text(text).map_err(fs_err)?;
        Ok(buf.len())
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: true,
            error: self.pending(),
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        let a = file_attr(&self.cg, self.def());
        Ok(Metadata {
            dev: self.fs.dev,
            inode: ((self.cg.id as usize) << 8) | (self.idx + 1),
            size: 0,
            blk_size: 4096,
            blocks: 0,
            atime: zero(),
            mtime: zero(),
            ctime: zero(),
            type_: FileType::File,
            mode: a.mode,
            nlinks: 1,
            uid: a.uid as usize,
            gid: a.gid as usize,
            rdev: 0,
        })
    }

    fn set_metadata(&self, m: &Metadata) -> Result<()> {
        let name = self.def().name;
        self.cg.st.lock().file_attrs.insert(
            name,
            cgroup::Attr {
                mode: m.mode & 0o7777,
                uid: m.uid as u32,
                gid: m.gid as u32,
            },
        );
        Ok(())
    }

    fn resize(&self, _len: usize) -> Result<()> {
        // `O_TRUNC` on an interface file does nothing.
        Ok(())
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        self.fs.clone()
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

/// `file` of `cg` changed: an inotify watch on it is told `IN_MODIFY`.
/// Called with no cgroup lock held.
pub fn notified(cg: &Cgroup, file: Notifying) {
    if !super::inotify::registry::active() {
        return;
    }
    let Some(idx) = FILES.iter().position(|d| d.notify == Some(file)) else {
        return;
    };
    let ino = ((cg.id as usize) << 8) | (idx + 1);
    super::inotify::registry::notify(
        (*V2_DEV, ino),
        super::inotify::What {
            mask: super::inotify::IN_MODIFY,
            name: None,
            cookie: 0,
            unlinked: false,
        },
    );
}

/// The root a `cgroup2` mount at a point of the table shows in
/// `/proc/<pid>/mountinfo`: `abs` (its cgroup's path from the hierarchy's
/// root, as it was mounted) seen from the reader's cgroup namespace.
pub fn mount_root_for_reader(abs: &str) -> String {
    let mut at = cgroup::root();
    for name in abs.split('/').filter(|n| !n.is_empty()) {
        match at.child(name) {
            Some(c) => at = c,
            None => return abs.to_string(),
        }
    }
    at.path_from(&cgroup::ns::current_root())
}

/// Whether `inode` is the root of a cgroup mount with files open.
pub fn busy_at(inode: &Arc<dyn INode>) -> bool {
    inode.downcast_ref::<CgDir>().is_some_and(|d| d.fs.busy())
}

/// Whether `inode` is on a cgroup mount `umount` took off its tree: not
/// anybody's to bind (`check_mnt`).
pub fn on_detached(inode: &Arc<dyn INode>) -> bool {
    any_mounted() && mount_of(inode).is_some_and(|fs| fs.is_detached())
}

/// The cgroup mount `inode` is a directory or file of.
pub fn mount_of(inode: &Arc<dyn INode>) -> Option<Arc<CgroupFs>> {
    if let Some(d) = inode.downcast_ref::<CgDir>() {
        return Some(d.fs.clone());
    }
    inode.downcast_ref::<CgFile>().map(|f| f.fs.clone())
}
