//! `/dev/pts`: devpts, whose entries are the slaves of the live pairs.
//!
//! A pair a `/dev/ptmx` open makes is `/dev/pts/N` from then until its master
//! is closed, as `devpts_pty_new` and `devpts_pty_kill` make and remove the
//! node on Linux. `ls /dev/pts` lists it, `stat` of the name is the inode a
//! descriptor of the slave is, and any name of it opens it: `/dev/pts/N`, `N`
//! from `/dev/pts`, a link. `/dev/pts` used to be an empty directory of devfs
//! and only the exact string `/dev/pts/N` opened a slave, so `ttyname` of a
//! pty, which reads `/proc/self/fd/N` and compares that name's `stat` with the
//! descriptor's, failed: `ENOENT` with musl, and `ENODEV` with glibc once it
//! had searched `/dev/pts` for the device and found nothing there.
//!
//! `/dev/pts` itself takes no mount options: it behaves as systemd and OpenRC
//! mount it, `gid=5,mode=620,ptmxmode=000`, which is what its line in
//! `/proc/mounts` says. A mount with `newinstance` is an [`Instance`] of its
//! own: its pairs are made by opening its own `ptmx`, only it lists them,
//! and its `mode=`, `uid=`, `gid=` and `ptmxmode=` are the kernel's
//! (`mode=600`, the opener's ids, `ptmxmode=000` by default). The numbers
//! stay one space for all of them, which nothing can tell from a space
//! each: a name only ever opens in the instance that made it.

use super::*;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// `DEVPTS_SUPER_MAGIC`.
pub const DEVPTS_SUPER_MAGIC: u64 = 0x1cd1;
/// The `tty` group, `gid=5`.
pub const TTY_GID: u32 = 5;
/// `mode=620`: the owner reads and writes, the `tty` group writes (`write`
/// and `wall` are setgid `tty`, and `mesg n` takes that bit away).
const SLAVE_MODE: u16 = 0o620;
/// `UNIX98_PTY_SLAVE_MAJOR`. The minor is the number, all twenty bits of it.
const SLAVE_MAJOR: usize = 136;
/// `s_blocksize` of devpts (`devpts_fill_super`), the `st_blksize` of
/// everything in it.
const BLOCK_SIZE: usize = 1024;

/// `st_dev` of `/dev/pts` and of every slave: a device of its own, as every
/// devpts instance is.
pub fn dev() -> usize {
    lazy_static! {
        static ref DEV: usize = rcore_fs::vfs::anon_dev();
    }
    *DEV
}

/// One devpts instance: `/dev/pts`, or a mount made with `newinstance`.
pub struct Instance {
    /// 0 for `/dev/pts`.
    id: u32,
    /// `st_dev` of its root, its `ptmx` and its slaves.
    dev: usize,
    /// `mode=`: a new slave's mode.
    mode: u16,
    /// `uid=` and `gid=`: a new slave's owner, or the opener's.
    uid: Option<u32>,
    gid: Option<u32>,
    /// `ptmxmode=`, and who mounted it, which its `ptmx` belongs to.
    ptmx_mode: u16,
    ptmx_owner: (u32, u32),
}

lazy_static! {
    static ref INITIAL: Arc<Instance> = Arc::new(Instance {
        id: 0,
        dev: dev(),
        mode: SLAVE_MODE,
        uid: None,
        gid: Some(TTY_GID),
        ptmx_mode: 0,
        ptmx_owner: (0, 0),
    });
}

static NEXT_INSTANCE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);

/// `ptmxmode=` and `mode=` are octal (`match_octal`), and only the
/// permission bits are kept (`S_IALLUGO`).
fn octal(v: &str) -> Option<u16> {
    u32::from_str_radix(v, 8).ok().map(|m| (m & 0o7777) as u16)
}

impl Instance {
    /// A `newinstance` mount with options `data`, by a mounter whose fsuid
    /// and fsgid are `owner` (`devpts_fill_super`, `parse_mount_options`).
    /// `EINVAL` for a value that does not parse.
    pub fn mount(data: &str, owner: (u32, u32)) -> Option<Arc<Instance>> {
        let mut inst = Instance {
            id: NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed),
            dev: rcore_fs::vfs::anon_dev(),
            mode: 0o600,
            uid: None,
            gid: None,
            ptmx_mode: 0,
            ptmx_owner: owner,
        };
        for opt in data.split(',').filter(|o| !o.is_empty()) {
            let (key, value) = opt.split_once('=').unwrap_or((opt, ""));
            match key {
                "mode" => inst.mode = octal(value)?,
                "ptmxmode" => inst.ptmx_mode = octal(value)?,
                "uid" => inst.uid = Some(value.parse().ok()?),
                "gid" => inst.gid = Some(value.parse().ok()?),
                _ => {}
            }
        }
        Some(Arc::new(inst))
    }

    /// The root of this instance.
    pub fn root(self: &Arc<Self>) -> Arc<dyn INode> {
        if self.id == 0 {
            return root();
        }
        Arc::new(DevPts {
            inst: self.clone(),
        })
    }
}

/// Whether `data` asks for an instance of its own.
pub fn wants_new_instance(data: &str) -> bool {
    data.split(',').any(|o| o == "newinstance")
}

/// Who a slave belongs to and its mode: the fsuid of whoever opened the
/// master, the `tty` group and `mode=620` to begin with (or what its
/// instance's options say), then what a `chown` or a `chmod` of it makes
/// them.
pub(super) struct Owner {
    uid: u32,
    gid: u32,
    mode: u16,
    inst: Arc<Instance>,
}

impl Owner {
    pub(super) fn of(uid: u32) -> Self {
        Self::in_instance(&INITIAL, uid, 0)
    }

    /// A new slave of `inst`, opened by `uid`/`gid` (`devpts_pty_new`).
    pub(super) fn in_instance(inst: &Arc<Instance>, uid: u32, gid: u32) -> Self {
        Owner {
            uid: inst.uid.unwrap_or(uid),
            gid: inst.gid.unwrap_or(gid),
            mode: inst.mode,
            inst: inst.clone(),
        }
    }
}

/// What `stat` of `/dev/pts/N` and `fstat` of a descriptor of the slave say,
/// which `ttyname` needs to be one inode. Its number is `N + 3`, as devpts
/// numbers them: the root is 1 and `ptmx` 2.
pub(super) fn slave_metadata(pty: &Pty) -> Metadata {
    let owner = pty.owner.lock();
    Metadata {
        dev: owner.inst.dev,
        inode: pty.id as usize + 3,
        size: 0,
        blk_size: BLOCK_SIZE,
        blocks: 0,
        atime: Timespec { sec: 0, nsec: 0 },
        mtime: Timespec { sec: 0, nsec: 0 },
        ctime: Timespec { sec: 0, nsec: 0 },
        type_: FileType::CharDevice,
        mode: owner.mode,
        nlinks: 1,
        uid: owner.uid as usize,
        gid: owner.gid as usize,
        rdev: make_rdev(SLAVE_MAJOR, pty.id as usize),
    }
}

/// `chown` and `chmod` of a slave, by its name or by a descriptor of it: what
/// `simple_setattr` keeps. Who may make them is the syscall's to ask.
pub(super) fn set_slave_metadata(pty: &Pty, metadata: &Metadata) -> Result<()> {
    let mut owner = pty.owner.lock();
    owner.uid = metadata.uid as u32;
    owner.gid = metadata.gid as u32;
    owner.mode = metadata.mode & 0o7777;
    Ok(())
}

/// The pair `/dev/pts/<name>` names: `name` written as devpts writes the
/// number (`"%d"`), so neither `01` nor `+1` is `1`.
fn number(name: &str) -> Option<u32> {
    let id: u32 = name.parse().ok()?;
    (id.to_string() == name).then_some(id)
}

/// A slave as `/dev/pts` names it. It is only a name until it is opened
/// ([`PtsNode::open`]): `stat`, `chmod` and an `O_PATH` descriptor reach the
/// pair without counting as an open slave.
pub struct PtsNode {
    pty: Arc<Pty>,
}

impl PtsNode {
    /// Open the slave this names, as opening `/dev/pts/N` does. `None` once
    /// its master is closed.
    pub fn open(&self) -> Option<Arc<dyn INode>> {
        open_slave(self.pty.clone())
    }
}

impl INode for PtsNode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus::default())
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(slave_metadata(&self.pty))
    }
    fn set_metadata(&self, metadata: &Metadata) -> Result<()> {
        set_slave_metadata(&self.pty, metadata)
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::pty::devpts::devpts_fs()
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

/// The root of a devpts instance.
pub struct DevPts {
    inst: Arc<Instance>,
}

lazy_static! {
    static ref ROOT: Arc<DevPts> = Arc::new(DevPts {
        inst: INITIAL.clone(),
    });
}

/// `/dev/pts`, for devfs to hold.
pub fn root() -> Arc<dyn INode> {
    ROOT.clone()
}

/// The pairs of `inst` whose master is open, by number.
fn live(inst: &Instance) -> Vec<(u32, Arc<Pty>)> {
    PTYS.lock()
        .iter()
        .filter(|(_, pty)| !pty.master_closed.load(Ordering::Relaxed))
        .filter(|(_, pty)| pty.owner.lock().inst.id == inst.id)
        .map(|(id, pty)| (*id, pty.clone()))
        .collect()
}

/// The `ptmx` of an instance made with `newinstance`: opening it makes a
/// pair of that instance (`ptmx_open` finds the instance from the inode).
/// `/dev/pts` has none, as before: `/dev/ptmx` is the devfs node.
pub struct PtmxNode {
    inst: Arc<Instance>,
}

impl PtmxNode {
    /// A new pair of this instance, the master's end, opened by `uid`/`gid`.
    pub fn open_master(&self, uid: u32, gid: u32) -> Arc<dyn INode> {
        super::alloc_ptmx_owned(Owner::in_instance(&self.inst, uid, gid))
    }
}

impl INode for PtmxNode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus::default())
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(Metadata {
            dev: self.inst.dev,
            inode: 2,
            size: 0,
            blk_size: BLOCK_SIZE,
            blocks: 0,
            atime: Timespec { sec: 0, nsec: 0 },
            mtime: Timespec { sec: 0, nsec: 0 },
            ctime: Timespec { sec: 0, nsec: 0 },
            type_: FileType::CharDevice,
            mode: self.inst.ptmx_mode,
            nlinks: 1,
            uid: self.inst.ptmx_owner.0 as usize,
            gid: self.inst.ptmx_owner.1 as usize,
            rdev: make_rdev(5, 2),
        })
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(DevPtsFs)
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

impl INode for DevPts {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus::default())
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(Metadata {
            dev: self.inst.dev,
            inode: 1,
            size: 0,
            blk_size: BLOCK_SIZE,
            blocks: 0,
            atime: Timespec { sec: 0, nsec: 0 },
            mtime: Timespec { sec: 0, nsec: 0 },
            ctime: Timespec { sec: 0, nsec: 0 },
            type_: FileType::Dir,
            mode: 0o755,
            nlinks: 2,
            uid: 0,
            gid: 0,
            rdev: 0,
        })
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            // The top of a filesystem the walk reaches without the mounts, as
            // `/proc` is: the walk finds what `..` is (`Walked::up`).
            "." | ".." => Ok(self.inst.root()),
            "ptmx" if self.inst.id != 0 => Ok(Arc::new(PtmxNode {
                inst: self.inst.clone(),
            })),
            name => {
                let id = number(name).ok_or(FsError::EntryNotFound)?;
                let (_, pty) = live(&self.inst)
                    .into_iter()
                    .find(|(n, _)| *n == id)
                    .ok_or(FsError::EntryNotFound)?;
                Ok(Arc::new(PtsNode { pty }))
            }
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        // An instance of its own lists its `ptmx` after `..`.
        let ptmx = usize::from(self.inst.id != 0);
        match id {
            0 => Ok(String::from(".")),
            1 => Ok(String::from("..")),
            2 if ptmx == 1 => Ok(String::from("ptmx")),
            i => live(&self.inst)
                .get(i - 2 - ptmx)
                .map(|(n, _)| n.to_string())
                .ok_or(FsError::EntryNotFound),
        }
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::pty::devpts::devpts_fs()
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

lazy_static::lazy_static! {
    static ref DEVPTS_FS: Arc<DevPtsFs> = Arc::new(DevPtsFs);
}

/// The one devpts object its nodes answer for `fs()` (see `procfs::proc_fs`).
pub fn devpts_fs() -> Arc<dyn FileSystem> {
    DEVPTS_FS.clone()
}

/// What `statfs` of `/dev/pts`, or of a slave, answers: `simple_statfs`.
pub struct DevPtsFs;

impl FileSystem for DevPtsFs {
    fn sync(&self) -> Result<()> {
        Ok(())
    }
    fn root_inode(&self) -> Arc<dyn INode> {
        root()
    }
    fn info(&self) -> FsInfo {
        FsInfo {
            bsize: kernel_hal::PAGE_SIZE,
            frsize: kernel_hal::PAGE_SIZE,
            blocks: 0,
            bfree: 0,
            bavail: 0,
            files: 0,
            ffree: 0,
            namemax: 255,
            ftype: DEVPTS_SUPER_MAGIC,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slave_is_named_by_its_number_as_devpts_writes_it() {
        assert_eq!(number("0"), Some(0));
        assert_eq!(number("42"), Some(42));
        for name in ["", "ptmx", "-1", "+1", "01", "1 ", "4294967296"] {
            assert_eq!(number(name), None, "{:?}", name);
        }
    }

    #[test]
    fn a_new_instance_has_its_own_ptmx_and_sees_only_its_own_pairs() {
        let a = Instance::mount("newinstance,ptmxmode=0620,mode=0622,gid=5", (7, 8)).unwrap();
        let b = Instance::mount("newinstance", (0, 0)).unwrap();
        assert!(Instance::mount("newinstance,mode=9", (0, 0)).is_none());
        let (ra, rb) = (a.root(), b.root());
        let ptmx = ra.find("ptmx").unwrap().metadata().unwrap();
        assert_eq!((ptmx.mode, ptmx.uid, ptmx.gid), (0o620, 7, 8));
        assert_eq!(rb.find("ptmx").unwrap().metadata().unwrap().mode, 0);
        assert!(root().find("ptmx").is_err(), "/dev/pts keeps none");
        assert_eq!(ra.get_entry(2).unwrap(), "ptmx");

        let master = ra
            .find("ptmx")
            .unwrap()
            .downcast_ref::<PtmxNode>()
            .unwrap()
            .open_master(3, 4);
        let n = master.downcast_ref::<PtyMaster>().unwrap().pty_id();
        let name = n.to_string();
        let slave = ra.find(&name).unwrap().metadata().unwrap();
        assert_eq!((slave.mode, slave.uid, slave.gid), (0o622, 3, 5));
        assert_eq!(slave.dev, ptmx.dev);
        assert!(rb.find(&name).is_err());
        assert!(root().find(&name).is_err());
        assert_eq!(ra.get_entry(3).unwrap(), name);
    }
}
