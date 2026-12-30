//! ext4 mounted by the kernel, with the code `eclipse-ext4` serves it with
//! (`vendor/ext4-rs`). What is changed stays in the code's memory until a
//! `sync`, an `fsync` or the unmount writes it, as Linux's page cache and
//! journal keep it until they write it back.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicBool, Ordering};

use ext4::layout::{FL_APPEND, FL_IMMUTABLE, FL_USER_MODIFIABLE, FL_USER_VISIBLE};
use ext4::{Error as E4, Ext4, FileKind};
use kernel_hal::user_path::{bytes_to_path, path_to_bytes as on_disk};
use lock::Mutex;

use super::block_mount::{backend_size, device_from_backend, MountBackend};
use super::btrfs_mount::DevAdapter;
use super::yielding::YieldingMutex;
use rcore_fs::vfs::{
    AtimeMode, FileSystem, FileType, FsError, FsInfo, INode, Metadata, PollStatus, Result,
    Timespec, XattrCall, XattrOut,
};

impl ext4::BlockDevice for DevAdapter {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> ext4::Result<()> {
        btrfs::BlockDevice::read_at(self, offset, buf).map_err(|_| E4::Io)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> ext4::Result<()> {
        btrfs::BlockDevice::write_at(self, offset, buf).map_err(|_| E4::Io)
    }
    fn sync(&self) -> ext4::Result<()> {
        btrfs::BlockDevice::sync(self).map_err(|_| E4::Io)
    }
    fn size(&self) -> u64 {
        btrfs::BlockDevice::size(self)
    }
}

pub(super) fn map_err(e: E4) -> FsError {
    match e {
        E4::Io => FsError::DeviceError,
        E4::BadSuperblock => FsError::WrongFs,
        E4::Corrupt(m) => {
            warn!("ext4: corrupt: {}", m);
            FsError::DeviceError
        }
        E4::Unsupported(m) => {
            warn!("ext4: unsupported: {}", m);
            FsError::NotSupported
        }
        E4::NotFound => FsError::EntryNotFound,
        E4::Exists => FsError::EntryExist,
        E4::NotDir => FsError::NotDir,
        E4::IsDir => FsError::IsDir,
        E4::NotEmpty => FsError::DirNotEmpty,
        E4::NoSpace => FsError::NoDeviceSpace,
        E4::Invalid => FsError::InvalidParam,
        E4::ReadOnly => FsError::ReadOnly,
        E4::NameTooLong => FsError::NameTooLong,
        E4::TooManyLinks => FsError::Errno(31),
        E4::FileTooBig => FsError::Errno(27),
        E4::NoData => FsError::EntryNotFound,
        E4::Range => FsError::OutOfRange,
        E4::NotPermitted => FsError::NotPermitted,
    }
}

fn wall_clock() -> (u64, u32) {
    let now = kernel_hal::timer::wall_clock_now();
    (now.as_secs(), now.subsec_nanos())
}

/// The device number of the volume with `uuid`, the same at each mount (a
/// file handle names it: generic/477).
fn stable_dev(uuid: [u8; 16]) -> usize {
    static DEVS: Mutex<Vec<([u8; 16], usize)>> = Mutex::new(Vec::new());
    let mut devs = DEVS.lock();
    if let Some((_, d)) = devs.iter().find(|(u, _)| *u == uuid) {
        return *d;
    }
    let d = rcore_fs::vfs::anon_dev();
    devs.push((uuid, d));
    d
}

pub struct Ext4MountFs {
    /// Waits by giving the CPU away ([`super::yielding`]): a holder may be
    /// waiting for a disk served from userspace.
    inner: YieldingMutex<Ext4>,
    this: Mutex<Weak<Self>>,
    dev: usize,
    /// How many inode objects of each inode number are alive: an inode
    /// that loses its last name while one is stays until the last goes.
    live: Mutex<BTreeMap<u64, usize>>,
    /// Inode numbers whose last object went, for [`Self::reap`].
    let_go: Mutex<Vec<u64>>,
    /// Inode numbers seen for the first time, whose ACLs [`Self::reap`]
    /// reads into the registry permission checks consult.
    acl_load: Mutex<Vec<u64>>,
    down: AtomicBool,
}

impl Ext4MountFs {
    pub fn open(backend: &MountBackend, read_only: bool) -> Result<Arc<Self>> {
        let size = backend_size(backend)?;
        let device = device_from_backend(backend)?;
        let adapter: Arc<dyn ext4::BlockDevice> =
            Arc::new(DevAdapter::for_backend(device, size, backend));
        let mut fs = Ext4::mount(adapter, read_only).map_err(map_err)?;
        fs.set_clock(wall_clock);
        let arc = Arc::new(Self {
            dev: stable_dev(fs.uuid()),
            inner: YieldingMutex::new(fs),
            this: Mutex::new(Weak::new()),
            live: Mutex::new(BTreeMap::new()),
            let_go: Mutex::new(Vec::new()),
            acl_load: Mutex::new(Vec::new()),
            down: AtomicBool::new(false),
        });
        *arc.this.lock() = Arc::downgrade(&arc);
        Ok(arc)
    }

    fn arc(&self) -> Arc<Self> {
        self.this.lock().upgrade().expect("Ext4MountFs dropped")
    }

    fn up(&self) -> Result<()> {
        if self.down.load(Ordering::Acquire) {
            Err(FsError::DeviceError)
        } else {
            Ok(())
        }
    }

    /// The volume, with what was let go handled first.
    pub(super) fn locked(&self) -> impl core::ops::DerefMut<Target = Ext4> + '_ {
        let mut fs = self.inner.lock();
        self.reap(&mut fs);
        fs
    }

    fn reap(&self, fs: &mut Ext4) {
        let fresh = core::mem::take(&mut *self.acl_load.lock());
        for ino in fresh {
            for (name, index) in [
                (super::acl::ACL_ACCESS, ext4::xattr::INDEX_POSIX_ACL_ACCESS),
                (super::acl::ACL_DEFAULT, ext4::xattr::INDEX_POSIX_ACL_DEFAULT),
            ] {
                if let Ok(v) = fs.xattr_get(ino, index, b"") {
                    if let Ok(v) = ext4::acl::from_disk(&v) {
                        let acl = super::acl::Acl::parse(&v).ok().flatten();
                        super::acl::remember(self.dev, ino as usize, name, acl);
                    }
                }
            }
        }
        let gone = core::mem::take(&mut *self.let_go.lock());
        for ino in gone {
            if self.live.lock().contains_key(&ino) || self.is_shut_down() {
                continue;
            }
            if let Err(e) = fs.set_open(ino, false) {
                warn!("ext4: freeing unlinked inode {} failed: {:?}", ino, e);
            }
        }
    }

    fn inode(&self, fs: &mut Ext4, ino: u64) -> Arc<Ext4MountINode> {
        let first = {
            let mut live = self.live.lock();
            let n = live.entry(ino).or_insert(0);
            *n += 1;
            *n == 1
        };
        if first {
            let _ = fs.set_open(ino, true);
            self.acl_load.lock().push(ino);
        }
        Arc::new(Ext4MountINode {
            fs: self.arc(),
            ino,
            kind: Mutex::new(None),
        })
    }

    fn flags_of(fs: &mut Ext4, ino: u64) -> Result<u32> {
        fs.inode_flags(ino).map_err(map_err)
    }

    /// `EPERM` for a change to an immutable or append-only inode.
    fn no_change(fs: &mut Ext4, ino: u64) -> Result<()> {
        if Self::flags_of(fs, ino)? & (FL_IMMUTABLE | FL_APPEND) != 0 {
            return Err(FsError::NotPermitted);
        }
        Ok(())
    }

    /// `EPERM` for taking `name` out of `dir`.
    fn guard_name(fs: &mut Ext4, dir: u64, name: &str) -> Result<()> {
        Self::no_change(fs, dir)?;
        match fs.lookup(dir, &*on_disk(name)) {
            Ok(ino) => Self::no_change(fs, ino),
            Err(_) => Ok(()),
        }
    }

    fn guard_dir(fs: &mut Ext4, dir: u64) -> Result<()> {
        if Self::flags_of(fs, dir)? & FL_IMMUTABLE != 0 {
            return Err(FsError::NotPermitted);
        }
        Ok(())
    }

    fn metadata_of(&self, st: &ext4::InodeStat, blk_size: usize) -> Metadata {
        let t = |x: (i64, u32)| Timespec {
            sec: x.0,
            nsec: x.1 as i32,
        };
        Metadata {
            dev: self.dev,
            inode: st.ino as usize,
            size: st.size as usize,
            blk_size,
            blocks: st.blocks as usize,
            atime: t(st.atime),
            mtime: t(st.mtime),
            ctime: t(st.ctime),
            type_: vfs_type(st.kind),
            mode: (st.mode & 0o7777) as u16,
            nlinks: st.nlink as usize,
            uid: st.uid as usize,
            gid: st.gid as usize,
            rdev: st.rdev as usize,
        }
    }
}

impl FileSystem for Ext4MountFs {
    fn shutdown(&self, flags: u32) -> Result<()> {
        // 2 (`NOLOGFLUSH`) drops what is not on the volume yet.
        if flags != 2 && !self.is_shut_down() {
            let _ = self.locked().sync();
        }
        self.down.store(true, Ordering::Release);
        Ok(())
    }

    fn is_shut_down(&self) -> bool {
        self.down.load(Ordering::Acquire)
    }

    fn updates_atime(&self) -> bool {
        true
    }

    fn sync(&self) -> Result<()> {
        let mut fs = self.locked();
        if self.is_shut_down() {
            return Ok(());
        }
        fs.sync().map_err(map_err)
    }

    fn root_inode(&self) -> Arc<dyn INode> {
        let mut fs = self.inner.lock();
        let root = fs.root_ino();
        self.inode(&mut fs, root)
    }

    fn info(&self) -> FsInfo {
        let st = self.inner.lock().fsinfo();
        FsInfo {
            bsize: st.block_size as usize,
            frsize: st.block_size as usize,
            blocks: st.blocks as usize,
            bfree: st.free_blocks as usize,
            bavail: st.avail_blocks as usize,
            files: st.files as usize,
            ffree: st.free_files as usize,
            namemax: 255,
            ftype: rcore_fs::vfs::EXT4_SUPER_MAGIC,
        }
    }
}

pub(super) struct Ext4MountINode {
    fs: Arc<Ext4MountFs>,
    ino: u64,
    kind: Mutex<Option<FileKind>>,
}

impl Drop for Ext4MountINode {
    fn drop(&mut self) {
        let mut live = self.fs.live.lock();
        let last = match live.get_mut(&self.ino) {
            Some(n) if *n > 1 => {
                *n -= 1;
                false
            }
            Some(_) => {
                live.remove(&self.ino);
                true
            }
            None => false,
        };
        drop(live);
        if last {
            self.fs.let_go.lock().push(self.ino);
        }
    }
}

fn vfs_type(kind: FileKind) -> FileType {
    match kind {
        FileKind::Regular => FileType::File,
        FileKind::Dir => FileType::Dir,
        FileKind::Symlink => FileType::SymLink,
        FileKind::CharDevice => FileType::CharDevice,
        FileKind::BlockDevice => FileType::BlockDevice,
        FileKind::Fifo => FileType::NamedPipe,
        FileKind::Socket => FileType::Socket,
    }
}

fn ext4_kind(type_: FileType) -> FileKind {
    match type_ {
        FileType::File => FileKind::Regular,
        FileType::Dir => FileKind::Dir,
        FileType::SymLink => FileKind::Symlink,
        FileType::CharDevice => FileKind::CharDevice,
        FileType::BlockDevice => FileKind::BlockDevice,
        FileType::NamedPipe => FileKind::Fifo,
        FileType::Socket => FileKind::Socket,
    }
}

fn read_from(bytes: &[u8], offset: usize, buf: &mut [u8]) -> usize {
    if offset >= bytes.len() {
        return 0;
    }
    let n = buf.len().min(bytes.len() - offset);
    buf[..n].copy_from_slice(&bytes[offset..offset + n]);
    n
}

/// An extended attribute's full name as ext4 keeps it, and whether its
/// value is an ACL (kept in ext4's own form).
fn split(name: &str) -> Result<(u8, Vec<u8>, bool)> {
    let bytes = on_disk(name);
    let (i, rest) = ext4::xattr::split_name(&bytes).ok_or(FsError::OpNotSupported)?;
    let acl = matches!(
        i,
        ext4::xattr::INDEX_POSIX_ACL_ACCESS | ext4::xattr::INDEX_POSIX_ACL_DEFAULT
    );
    Ok((i, rest.to_vec(), acl))
}

impl Ext4MountINode {
    fn kind(&self, fs: &mut Ext4) -> Result<FileKind> {
        let mut k = self.kind.lock();
        if let Some(kind) = *k {
            return Ok(kind);
        }
        let kind = fs.stat(self.ino).map_err(map_err)?.kind;
        *k = Some(kind);
        Ok(kind)
    }

    fn lock(&self) -> Result<impl core::ops::DerefMut<Target = Ext4> + '_> {
        let fs = self.fs.locked();
        self.fs.up()?;
        Ok(fs)
    }
}

impl INode for Ext4MountINode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        let mut fs = self.lock()?;
        match self.kind(&mut fs)? {
            FileKind::Dir => Err(FsError::IsDir),
            FileKind::Symlink => {
                let target = fs.read_link(self.ino).map_err(map_err)?;
                Ok(read_from(&target, offset, buf))
            }
            _ => fs.read(self.ino, offset as u64, buf).map_err(map_err),
        }
    }

    fn read_at_atime(&self, offset: usize, buf: &mut [u8], atime: AtimeMode) -> Result<usize> {
        let n = self.read_at(offset, buf)?;
        if atime == AtimeMode::Never {
            return Ok(n);
        }
        let mut fs = self.fs.locked();
        if let Ok(st) = fs.stat(self.ino) {
            if st.kind == FileKind::Regular && st.flags & ext4::layout::FL_NOATIME == 0 {
                let (s, ns) = wall_clock();
                let now = (s as i64, ns);
                let moves = match atime {
                    AtimeMode::Strict => st.atime != now,
                    _ => {
                        st.atime <= st.mtime
                            || st.atime <= st.ctime
                            || now.0.saturating_sub(st.atime.0) >= 24 * 3600
                    }
                };
                if moves {
                    let _ = fs.touch_atime(self.ino, now);
                }
            }
        }
        Ok(n)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut fs = self.lock()?;
        let flags = Ext4MountFs::flags_of(&mut fs, self.ino)?;
        if flags & FL_IMMUTABLE != 0 {
            return Err(FsError::NotPermitted);
        }
        let kind = self.kind(&mut fs)?;
        if flags & FL_APPEND != 0 {
            let size = fs.stat(self.ino).map_err(map_err)?.size;
            if (offset as u64) < size {
                return Err(FsError::NotPermitted);
            }
        }
        match kind {
            FileKind::Dir => Err(FsError::IsDir),
            FileKind::Symlink => fs
                .write_symlink(self.ino, offset as u64, buf)
                .map_err(map_err),
            _ => fs.write(self.ino, offset as u64, buf).map_err(map_err),
        }
    }

    fn poll(&self) -> Result<PollStatus> {
        let mut fs = self.fs.locked();
        let kind = self.kind(&mut fs)?;
        Ok(PollStatus {
            read: true,
            write: kind != FileKind::Dir,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        let mut fs = self.fs.locked();
        let st = fs.stat(self.ino).map_err(map_err)?;
        let bs = fs.block_size();
        Ok(self.fs.metadata_of(&st, bs))
    }

    fn set_metadata(&self, m: &Metadata) -> Result<()> {
        let mut fs = self.lock()?;
        let flags = Ext4MountFs::flags_of(&mut fs, self.ino)?;
        if flags & FL_IMMUTABLE != 0 {
            return Err(FsError::NotPermitted);
        }
        if flags & FL_APPEND != 0 {
            let st = fs.stat(self.ino).map_err(map_err)?;
            if st.mode & 0o7777 != m.mode as u32 & 0o7777
                || st.uid != m.uid as u32
                || st.gid != m.gid as u32
            {
                return Err(FsError::NotPermitted);
            }
        }
        fs.set_attr(
            self.ino,
            Some(m.mode as u32),
            Some(m.uid as u32),
            Some(m.gid as u32),
            Some((m.atime.sec, m.atime.nsec as u32)),
            Some((m.mtime.sec, m.mtime.nsec as u32)),
        )
        .map_err(map_err)
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        let mut fs = self.lock()?;
        let ino = match name {
            "." | "" => self.ino,
            ".." => fs.parent(self.ino).map_err(map_err)?,
            name => fs.lookup(self.ino, &*on_disk(name)).map_err(map_err)?,
        };
        Ok(self.fs.inode(&mut fs, ino))
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        Ok(self.get_entry_with_metadata(id)?.1)
    }

    fn get_entry_with_metadata(&self, id: usize) -> Result<(Metadata, String)> {
        match id {
            0 => Ok((self.metadata()?, String::from("."))),
            1 => Ok((self.find("..")?.metadata()?, String::from(".."))),
            i => {
                let mut fs = self.lock()?;
                let entries = fs.readdir(self.ino).map_err(map_err)?;
                let e = entries.get(i - 2).ok_or(FsError::EntryNotFound)?;
                let st = fs.stat(e.ino).map_err(map_err)?;
                let bs = fs.block_size();
                Ok((
                    self.fs.metadata_of(&st, bs),
                    bytes_to_path(&e.name_bytes).into_owned(),
                ))
            }
        }
    }

    fn create2(&self, name: &str, type_: FileType, mode: u32, data: usize) -> Result<Arc<dyn INode>> {
        let mut fs = self.lock()?;
        Ext4MountFs::guard_dir(&mut fs, self.ino)?;
        let ino = fs
            .create(self.ino, &*on_disk(name), ext4_kind(type_), mode, data as u64)
            .map_err(map_err)?;
        Ok(self.fs.inode(&mut fs, ino))
    }

    fn unlink(&self, name: &str) -> Result<()> {
        let mut fs = self.lock()?;
        Ext4MountFs::guard_name(&mut fs, self.ino, name)?;
        fs.unlink(self.ino, &*on_disk(name)).map_err(map_err)
    }

    fn link(&self, name: &str, other: &Arc<dyn INode>) -> Result<()> {
        let other = other
            .downcast_ref::<Ext4MountINode>()
            .ok_or(FsError::NotSameFs)?;
        if !Arc::ptr_eq(&self.fs, &other.fs) {
            return Err(FsError::NotSameFs);
        }
        let mut fs = self.lock()?;
        Ext4MountFs::guard_dir(&mut fs, self.ino)?;
        Ext4MountFs::no_change(&mut fs, other.ino)?;
        fs.link(self.ino, &*on_disk(name), other.ino).map_err(map_err)
    }

    fn exchange(&self, name: &str, target: &Arc<dyn INode>, target_name: &str) -> Result<()> {
        let target = target
            .downcast_ref::<Ext4MountINode>()
            .ok_or(FsError::NotSameFs)?;
        if !Arc::ptr_eq(&self.fs, &target.fs) {
            return Err(FsError::NotSameFs);
        }
        let mut fs = self.lock()?;
        Ext4MountFs::guard_name(&mut fs, self.ino, name)?;
        Ext4MountFs::guard_name(&mut fs, target.ino, target_name)?;
        fs.exchange(self.ino, &*on_disk(name), target.ino, &*on_disk(target_name))
            .map_err(map_err)
    }

    fn move_(&self, old_name: &str, target: &Arc<dyn INode>, new_name: &str) -> Result<()> {
        let target = target
            .downcast_ref::<Ext4MountINode>()
            .ok_or(FsError::NotSameFs)?;
        if !Arc::ptr_eq(&self.fs, &target.fs) {
            return Err(FsError::NotSameFs);
        }
        let mut fs = self.lock()?;
        Ext4MountFs::guard_name(&mut fs, self.ino, old_name)?;
        Ext4MountFs::guard_dir(&mut fs, target.ino)?;
        Ext4MountFs::guard_name(&mut fs, target.ino, new_name)?;
        fs.rename(self.ino, &*on_disk(old_name), target.ino, &*on_disk(new_name))
            .map_err(map_err)
    }

    fn resize(&self, len: usize) -> Result<()> {
        let mut fs = self.lock()?;
        Ext4MountFs::no_change(&mut fs, self.ino)?;
        fs.truncate(self.ino, len as u64).map_err(map_err)
    }

    fn xattr(&self, call: XattrCall<'_>) -> Option<Result<XattrOut>> {
        let mut fs = match self.lock() {
            Ok(fs) => fs,
            Err(e) => return Some(Err(e)),
        };
        let r = (|| -> Result<XattrOut> {
            match call {
                XattrCall::Get(name) => {
                    let (i, rest, acl) = split(name)?;
                    let v = fs.xattr_get(self.ino, i, &rest).map_err(map_err)?;
                    Ok(XattrOut::Value(if acl {
                        ext4::acl::from_disk(&v).map_err(map_err)?
                    } else {
                        v
                    }))
                }
                XattrCall::List => {
                    let mut out = Vec::new();
                    for x in fs.xattr_list(self.ino).map_err(map_err)? {
                        if let Some(full) = ext4::xattr::full_name(x.index, &x.name) {
                            out.extend_from_slice(bytes_to_path(&full).as_bytes());
                            out.push(0);
                        }
                    }
                    Ok(XattrOut::Names(out))
                }
                XattrCall::Set { name, value, flags } => {
                    Ext4MountFs::no_change(&mut fs, self.ino)?;
                    let (i, rest, acl) = split(name)?;
                    let v = if acl {
                        ext4::acl::to_disk(value).map_err(map_err)?
                    } else {
                        value.to_vec()
                    };
                    fs.xattr_set(self.ino, i, &rest, Some(&v), flags & 3)
                        .map_err(map_err)?;
                    Ok(XattrOut::Done)
                }
                XattrCall::Remove(name) => {
                    Ext4MountFs::no_change(&mut fs, self.ino)?;
                    let (i, rest, _) = split(name)?;
                    fs.xattr_set(self.ino, i, &rest, None, 0).map_err(map_err)?;
                    Ok(XattrOut::Done)
                }
            }
        })();
        Some(r)
    }

    fn punch_hole(&self, offset: usize, len: usize) -> Option<Result<()>> {
        let mut fs = match self.lock() {
            Ok(fs) => fs,
            Err(e) => return Some(Err(e)),
        };
        if let Err(e) = Ext4MountFs::no_change(&mut fs, self.ino) {
            return Some(Err(e));
        }
        Some(fs.punch_hole(self.ino, offset as u64, len as u64).map_err(map_err))
    }

    fn preallocate(&self, offset: usize, len: usize) -> Option<Result<()>> {
        let mut fs = match self.lock() {
            Ok(fs) => fs,
            Err(e) => return Some(Err(e)),
        };
        Some(
            fs.fallocate(self.ino, offset as u64, len as u64, true)
                .map_err(map_err),
        )
    }

    fn seek_data_hole(&self, data: bool, offset: usize) -> Option<Option<usize>> {
        let mut fs = self.lock().ok()?;
        if self.kind(&mut fs).ok()? != FileKind::Regular {
            return None;
        }
        let at = fs.seek_data_hole(self.ino, data, offset as u64).ok()?;
        Some(at.map(|a| a as usize))
    }

    fn fs_flags(&self) -> Option<u32> {
        let mut fs = self.fs.locked();
        Some(fs.inode_flags(self.ino).ok()? & FL_USER_VISIBLE)
    }

    fn set_fs_flags(&self, flags: u32) -> Option<Result<()>> {
        let mut fs = match self.lock() {
            Ok(fs) => fs,
            Err(e) => return Some(Err(e)),
        };
        let old = match fs.inode_flags(self.ino) {
            Ok(f) => f,
            Err(e) => return Some(Err(map_err(e))),
        };
        if flags & !FL_USER_VISIBLE != 0 {
            return Some(Err(FsError::OpNotSupported));
        }
        let new = (old & !FL_USER_MODIFIABLE) | (flags & FL_USER_MODIFIABLE);
        Some(fs.set_inode_flags(self.ino, new).map_err(map_err))
    }

    fn birth_time(&self) -> Option<Timespec> {
        let mut fs = self.fs.locked();
        let st = fs.stat(self.ino).ok()?;
        Some(Timespec {
            sec: st.crtime.0,
            nsec: st.crtime.1 as i32,
        })
    }

    fn find_by_ino(&self, ino: usize) -> Option<Result<Arc<dyn INode>>> {
        let mut fs = match self.lock() {
            Ok(fs) => fs,
            Err(e) => return Some(Err(e)),
        };
        let ino = ino as u64;
        Some(match fs.stat(ino) {
            Ok(st) if st.nlink > 0 || fs.is_orphan(ino) => {
                Ok(self.fs.inode(&mut fs, ino) as Arc<dyn INode>)
            }
            _ => Err(FsError::EntryNotFound),
        })
    }

    fn device_number(&self) -> Option<usize> {
        let mut fs = self.fs.locked();
        let st = fs.stat(self.ino).ok()?;
        match st.kind {
            FileKind::CharDevice | FileKind::BlockDevice if st.rdev != 0 => Some(st.rdev as usize),
            _ => None,
        }
    }

    fn sync_all(&self) -> Result<()> {
        let mut fs = self.lock()?;
        fs.sync().map_err(map_err)
    }

    fn sync_data(&self) -> Result<()> {
        self.sync_all()
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        self.fs.clone()
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

/// Whether `inode` is one of a mounted ext4 (whose reads hold the
/// volume's lock across the device command).
pub(super) fn owns(inode: &dyn INode) -> bool {
    inode.downcast_ref::<Ext4MountINode>().is_some()
}

pub fn open_ext4(backend: &MountBackend, read_only: bool) -> Result<Arc<dyn FileSystem>> {
    Ext4MountFs::open(backend, read_only).map(|fs| fs as Arc<dyn FileSystem>)
}
