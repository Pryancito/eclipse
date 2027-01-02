//! A `proc` mount of its own (`mount -t proc proc DIR -o ...`): the same
//! files as `/proc`, seen through the mount's options and with a device
//! number of its own, as every procfs superblock has (`proc_fill_super`).
//!
//! - `subset=pid`: the root holds only the process directories, `self` and
//!   `thread-self` (`proc_root_lookup` with `pidonly`).
//! - `hidepid=1` (`noaccess`): another user's process directory is listed
//!   but nothing in it can be opened; `hidepid=2` (`invisible`) and
//!   `hidepid=4` (`ptraceable`): it is not there at all. Root, and a holder
//!   of `CAP_SYS_PTRACE`, see everything (`has_pid_permissions`).
//!
//! Everything below the root is the inner inode wrapped again, so a `stat`
//! anywhere in the mount says the mount's device; the wrapper is invisible
//! to a downcast (`as_any_ref` is the inner inode's), so whatever looks for
//! a procfs type of its own still finds it.

use super::*;
use crate::process::CAP_SYS_ADMIN;
use alloc::boxed::Box;
use rcore_fs::vfs::{AtimeMode, MMapArea};

/// The options of one mount.
pub struct ViewOptions {
    dev: usize,
    subset_pid: bool,
    hidepid: u8,
}

impl ViewOptions {
    /// `proc_parse_param` of `data`; `None` (`EINVAL`) for a `hidepid` or
    /// `subset` it does not know.
    pub fn parse(data: &str) -> Option<Self> {
        let mut o = ViewOptions {
            dev: rcore_fs::vfs::anon_dev(),
            subset_pid: false,
            hidepid: 0,
        };
        for opt in data.split(',').filter(|s| !s.is_empty()) {
            let (key, value) = opt.split_once('=').unwrap_or((opt, ""));
            match key {
                "hidepid" => {
                    o.hidepid = match value {
                        "0" | "off" => 0,
                        "1" | "noaccess" => 1,
                        "2" | "invisible" => 2,
                        "4" | "ptraceable" => 4,
                        _ => return None,
                    }
                }
                "subset" => match value {
                    "pid" => o.subset_pid = true,
                    _ => return None,
                },
                _ => {}
            }
        }
        Some(o)
    }

    /// Whether `data` asks for anything a shared `/proc` cannot give.
    pub fn wanted(data: &str) -> bool {
        data.split(',')
            .any(|o| o.starts_with("hidepid=") || o.starts_with("subset="))
    }
}

/// The filesystem of one such mount.
pub struct ProcViewFS {
    inner: Arc<dyn FileSystem>,
    opts: Arc<ViewOptions>,
}

impl ProcViewFS {
    pub fn new(inner: Arc<dyn FileSystem>, opts: ViewOptions) -> Self {
        Self {
            inner,
            opts: Arc::new(opts),
        }
    }
}

impl FileSystem for ProcViewFS {
    fn sync(&self) -> Result<()> {
        Ok(())
    }
    fn root_inode(&self) -> Arc<dyn INode> {
        Arc::new(View {
            inner: self.inner.root_inode(),
            opts: self.opts.clone(),
            depth: Depth::Root,
        })
    }
    fn info(&self) -> FsInfo {
        self.inner.info()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Depth {
    Root,
    /// A process directory the caller may not look into (`hidepid=1`).
    Barred,
    Below,
}

struct View {
    inner: Arc<dyn INode>,
    opts: Arc<ViewOptions>,
    depth: Depth,
}

/// The caller's effective uid and whether it sees every process.
fn caller() -> (u32, bool) {
    let proc = kernel_hal::thread::get_current_thread()
        .and_then(|t| t.downcast::<zircon_object::task::Thread>().ok())
        .map(|t| t.proc().clone());
    match proc.as_ref().and_then(|p| p.try_linux()) {
        Some(lp) => {
            let euid = lp.credentials().euid;
            (
                euid,
                euid == 0 || lp.capable(19) || lp.capable(CAP_SYS_ADMIN),
            )
        }
        None => (0, true),
    }
}

fn is_pid(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit())
}

impl View {
    fn wrap(&self, inner: Arc<dyn INode>, depth: Depth) -> Arc<dyn INode> {
        Arc::new(View {
            inner,
            opts: self.opts.clone(),
            depth,
        })
    }

    /// What the root shows of `name`: `None` hidden, else how deep it is.
    fn root_admits(&self, name: &str) -> Option<Depth> {
        if name == "." || name == ".." {
            return Some(Depth::Root);
        }
        if !is_pid(name) {
            return (!self.opts.subset_pid || name == "self" || name == "thread-self")
                .then_some(Depth::Below);
        }
        if self.opts.hidepid == 0 {
            return Some(Depth::Below);
        }
        let (euid, all) = caller();
        let owner = self.inner.find(name).ok()?.metadata().ok()?.uid as u32;
        if all || owner == euid {
            Some(Depth::Below)
        } else if self.opts.hidepid == 1 {
            Some(Depth::Barred)
        } else {
            None
        }
    }

    /// The names of the root, as the mount shows them.
    fn root_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        let mut i = 0;
        while let Ok(name) = self.inner.get_entry(i) {
            i += 1;
            if self.root_admits(&name).is_some() {
                names.push(name);
            }
        }
        names
    }
}

impl INode for View {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        self.inner.read_at(offset, buf)
    }
    fn read_at_atime(&self, offset: usize, buf: &mut [u8], atime: AtimeMode) -> Result<usize> {
        self.inner.read_at_atime(offset, buf, atime)
    }
    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        self.inner.write_at(offset, buf)
    }
    fn poll(&self) -> Result<PollStatus> {
        self.inner.poll()
    }
    fn async_poll<'a>(
        &'a self,
    ) -> core::pin::Pin<Box<dyn core::future::Future<Output = Result<PollStatus>> + Send + Sync + 'a>>
    {
        self.inner.async_poll()
    }
    fn metadata(&self) -> Result<Metadata> {
        let mut m = self.inner.metadata()?;
        m.dev = self.opts.dev;
        Ok(m)
    }
    fn walk_metadata(&self) -> Result<Metadata> {
        let mut m = self.inner.walk_metadata()?;
        m.dev = self.opts.dev;
        Ok(m)
    }
    fn set_metadata(&self, metadata: &Metadata) -> Result<()> {
        self.inner.set_metadata(metadata)
    }
    fn resize(&self, len: usize) -> Result<()> {
        self.inner.resize(len)
    }
    fn create(&self, name: &str, type_: FileType, mode: u32) -> Result<Arc<dyn INode>> {
        self.inner.create(name, type_, mode)
    }
    fn unlink(&self, name: &str) -> Result<()> {
        self.inner.unlink(name)
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match self.depth {
            Depth::Barred if name != "." && name != ".." => Err(FsError::NoPermission),
            Depth::Root => {
                let depth = self.root_admits(name).ok_or(FsError::EntryNotFound)?;
                Ok(self.wrap(self.inner.find(name)?, depth))
            }
            _ => Ok(self.wrap(self.inner.find(name)?, Depth::Below)),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match self.depth {
            Depth::Root if id >= 2 => self
                .root_names()
                .into_iter()
                .filter(|n| n != "." && n != "..")
                .nth(id - 2)
                .ok_or(FsError::EntryNotFound),
            Depth::Barred if id >= 2 => Err(FsError::NoPermission),
            _ => self.inner.get_entry(id),
        }
    }
    fn get_entry_with_metadata(&self, id: usize) -> Result<(Metadata, String)> {
        let name = self.get_entry(id)?;
        let node = match name.as_str() {
            "." => self.metadata()?,
            ".." if self.depth == Depth::Root => self.metadata()?,
            _ => self.find(&name)?.metadata()?,
        };
        Ok((node, name))
    }
    fn jump(&self) -> Option<Result<(Arc<dyn INode>, String)>> {
        self.inner.jump()
    }
    fn seq_text(&self) -> Option<Result<Vec<u8>>> {
        self.inner.seq_text()
    }
    fn io_control(&self, cmd: u32, data: usize) -> Result<usize> {
        self.inner.io_control(cmd, data)
    }
    fn mmap(&self, area: MMapArea) -> Result<()> {
        self.inner.mmap(area)
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        self.inner.fs()
    }
    fn as_any_ref(&self) -> &dyn Any {
        match self.depth {
            // The root answers for itself: its listing is the filtered one,
            // not the fast path `root_entry_at` takes for `ProcRootINode`.
            Depth::Root => self,
            _ => self.inner.as_any_ref(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_options_are_read_as_proc_parse_param_reads_them() {
        let o = ViewOptions::parse("rw,hidepid=invisible,subset=pid").unwrap();
        assert_eq!((o.hidepid, o.subset_pid), (2, true));
        assert_eq!(ViewOptions::parse("hidepid=1").unwrap().hidepid, 1);
        assert!(ViewOptions::parse("hidepid=3").is_none());
        assert!(ViewOptions::parse("subset=net").is_none());
        assert!(ViewOptions::wanted("hidepid=2"));
        assert!(!ViewOptions::wanted("rw,nosuid"));
        assert_ne!(
            ViewOptions::parse("").unwrap().dev,
            ViewOptions::parse("").unwrap().dev
        );
    }

    #[test]
    fn subset_pid_leaves_the_processes_and_self_and_its_device_is_its_own() {
        let fs = ProcViewFS::new(
            Arc::new(ProcFS::new()),
            ViewOptions::parse("subset=pid").unwrap(),
        );
        let root = fs.root_inode();
        assert!(root.find("cpuinfo").is_err());
        assert!(root.find("self").is_ok());
        let names = root.root_listing();
        assert!(
            names
                .iter()
                .all(|n| is_pid(n) || n == "self" || n == "thread-self"),
            "{:?}",
            names
        );
        assert_ne!(
            root.metadata().unwrap().dev,
            ProcFS::new().root_inode().metadata().unwrap().dev
        );
    }

    /// `hidepid=` as `has_pid_permissions` decides it, for a caller of
    /// uid 1000 looking at a process of uid 2000 and at itself (#3479, from
    /// kselftest `proc-multiple-procfs`): `(listed, looked up, its files
    /// open, own files open)`.
    ///
    /// Fixed pids live in 63_76x here.
    fn seen_with(caller: u64, other: u64, opts: &str) -> (bool, bool, bool, bool) {
        use crate::process::ProcessExt;
        use crate::thread::ThreadExt;
        use alloc::string::ToString;
        use rcore_fs_ramfs::RamFS;
        use zircon_object::task::{Thread, ROOT_JOB};
        let of = |pid, uid| {
            let p = Process::create_linux(&ROOT_JOB, RamFS::new(), 0, None, pid).unwrap();
            p.linux().set_resuid(uid, uid, uid).unwrap();
            p
        };
        let them = of(other, 2000);
        let me = of(caller, 1000);
        let thread = Thread::create_linux(&me).unwrap();
        let seen = async_std::task::block_on(async {
            kernel_hal::thread::set_current_thread(Some(thread.clone()));
            let fs = ProcViewFS::new(Arc::new(ProcFS::new()), ViewOptions::parse(opts).unwrap());
            let root = fs.root_inode();
            let (o, s) = (them.id().to_string(), me.id().to_string());
            let listed = root.root_listing().contains(&o);
            let dir = root.find(&o);
            let opens = match &dir {
                Ok(d) => match d.find("status") {
                    Ok(_) => true,
                    Err(e) => {
                        assert_eq!(e, FsError::NoPermission, "a barred file is EACCES");
                        false
                    }
                },
                Err(e) => {
                    assert_eq!(*e, FsError::EntryNotFound, "a hidden one is ENOENT");
                    false
                }
            };
            let own = root.find(&s).is_ok_and(|d| d.find("status").is_ok());
            kernel_hal::thread::set_current_thread(None);
            (listed, dir.is_ok(), opens, own)
        });
        thread.terminate_abandoned();
        seen
    }

    #[test]
    fn hidepid_0_hides_nothing() {
        assert_eq!(
            seen_with(63_760, 63_761, "hidepid=0"),
            (true, true, true, true)
        );
    }

    #[test]
    fn hidepid_1_lists_another_users_process_but_bars_its_files() {
        assert_eq!(
            seen_with(63_762, 63_763, "hidepid=noaccess"),
            (true, true, false, true)
        );
    }

    #[test]
    fn hidepid_2_hides_another_users_process_altogether() {
        assert_eq!(
            seen_with(63_764, 63_765, "hidepid=2"),
            (false, false, false, true)
        );
    }

    trait Listing {
        fn root_listing(&self) -> Vec<String>;
    }
    impl Listing for Arc<dyn INode> {
        fn root_listing(&self) -> Vec<String> {
            (2..).map_while(|i| self.get_entry(i).ok()).collect()
        }
    }
}
