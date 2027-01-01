//! ext4 mounted by the kernel, with the code `eclipse-ext4` serves it with
//! (`vendor/ext4-rs`). What is changed stays in the code's memory until a
//! `sync`, an `fsync` or the unmount writes it, as Linux's page cache and
//! journal keep it until they write it back.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use ext4::layout::{FL_APPEND, FL_IMMUTABLE, FL_USER_MODIFIABLE, FL_USER_VISIBLE};
use ext4::{Error as E4, Ext4, FileKind};
use kernel_hal::user_path::{bytes_to_path, path_to_bytes as on_disk};
use lock::Mutex;

use super::block_mount::{backend_size, device_from_backend, MountBackend};
use super::btrfs_mount::DevAdapter;
use super::yielding::YieldingMutex;
use zcore_drivers::scheme::BlockScheme;

mod crypt;
mod defrag;
mod quota;
#[cfg(test)]
mod tests;
mod verity;
use crypt::with_blocks;
pub use crypt::{ext4_fscrypt_ioctl, IoctlCaller};
pub use defrag::ext4_move_extents;
pub(crate) use quota::{apply_mount_options, ext4_quota_ops, kept_quota_words};
pub use quota::{
    ext4_fallocate_check, ext4_projid, ext4_resize_fs, ext4_set_projid, ext4_statfs_project,
    ext4_zero_range, is_ext4_inode,
};
use rcore_fs::vfs::{
    AtimeMode, FileSystem, FileType, FsError, FsInfo, INode, Metadata, PollStatus, Result,
    Timespec, XattrCall, XattrOut,
};
pub(super) use verity::{ext4_note_writer, ext4_verity_target};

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
        E4::QuotaExceeded => FsError::Errno(122),
        E4::CrossDevice => FsError::NotSameFs,
        E4::Busy => FsError::Busy,
        E4::Access => FsError::Errno(13),
        E4::NoQuota => FsError::Errno(3),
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
    /// The disk it is on, when it is on one (not on a file): where a swap
    /// file on it is written, past the filesystem.
    disk: Option<Arc<dyn BlockScheme>>,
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
    /// fscrypt: the master keys, and the inodes unlocked.
    crypt: crypt::CryptState,
    /// fs-verity: the verity files seen, and those being enabled.
    verity: super::verity_files::VerityFiles,
    /// The quota mount options (`quota::OPT_*`).
    quota_opts: AtomicU8,
}

impl Ext4MountFs {
    /// `rdev`, the block device's number, is the mount's `st_dev`, as on
    /// Linux; a volume in a file gets one of its own.
    pub fn open(backend: &MountBackend, read_only: bool, rdev: Option<usize>) -> Result<Arc<Self>> {
        let size = backend_size(backend)?;
        let device = device_from_backend(backend)?;
        let adapter: Arc<dyn ext4::BlockDevice> =
            Arc::new(DevAdapter::for_backend(device, size, backend));
        let mut fs = Ext4::mount(adapter, read_only).map_err(map_err)?;
        fs.set_clock(wall_clock);
        fs.set_quota_ignore(quota::may_pass_limits);
        fs.set_reserve_check(quota::may_use_reserve);
        let disk = match backend {
            MountBackend::Block(b) => Some(b.clone()),
            MountBackend::File(_) => None,
        };
        let arc = Arc::new(Self {
            dev: rdev.unwrap_or_else(|| stable_dev(fs.uuid())),
            inner: YieldingMutex::new(fs),
            disk,
            this: Mutex::new(Weak::new()),
            live: Mutex::new(BTreeMap::new()),
            let_go: Mutex::new(Vec::new()),
            acl_load: Mutex::new(Vec::new()),
            down: AtomicBool::new(false),
            crypt: Default::default(),
            verity: Default::default(),
            quota_opts: AtomicU8::new(0),
        });
        *arc.this.lock() = Arc::downgrade(&arc);
        if arc.inner.lock().has_feature_encrypt() {
            note_encrypting(arc.dev);
        }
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
                (
                    super::acl::ACL_DEFAULT,
                    ext4::xattr::INDEX_POSIX_ACL_DEFAULT,
                ),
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
            if self.live.lock().contains_key(&ino) {
                continue;
            }
            if fs.stat(ino).map_or(true, |st| st.nlink == 0) {
                // Unlinked: freed below, and its number free for another.
                self.forget_unlocked(ino);
                self.verity.forget(ino);
            }
            self.crypt_release(ino);
            if self.is_shut_down() {
                continue;
            }
            if let Err(e) = fs.set_open(ino, false) {
                warn!("ext4: freeing unlinked inode {} failed: {:?}", ino, e);
            }
        }
    }

    fn inode(&self, fs: &mut Ext4, ino: u64) -> Arc<Ext4MountINode> {
        self.inode_pinned(fs, ino, None)
    }

    /// `ino`, found in directory `dir`: holding the directory too when it
    /// is encrypted.
    fn inode_in(&self, fs: &mut Ext4, ino: u64, dir: u64) -> Arc<Ext4MountINode> {
        let pin = match fs.is_encrypted(dir) {
            Ok(true) if dir != ino => Some(self.inode(fs, dir)),
            _ => None,
        };
        self.inode_pinned(fs, ino, pin)
    }

    fn inode_pinned(
        &self,
        fs: &mut Ext4,
        ino: u64,
        pin: Option<Arc<Ext4MountINode>>,
    ) -> Arc<Ext4MountINode> {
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
            _pin: pin,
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
    fn guard_name(fs: &mut Ext4, dir: u64, name: &[u8]) -> Result<()> {
        Self::no_change(fs, dir)?;
        match fs.lookup(dir, name) {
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
            let _ = self.locked().unmount();
        }
        self.down.store(true, Ordering::Release);
        Ok(())
    }

    fn as_any_ref(&self) -> Option<&dyn Any> {
        Some(self)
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
    /// In an encrypted directory, the directory it was found in, held as
    /// a dentry holds its parent: the directory keeps its key while this
    /// inode does (a key removed with files busy still names them).
    _pin: Option<Arc<Ext4MountINode>>,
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
    /// Whether this is a verity file.
    fn is_verity(&self, fs: &mut Ext4) -> Result<bool> {
        Ok(Ext4MountFs::flags_of(fs, self.ino)? & ext4::layout::FL_VERITY != 0)
    }

    /// `EPERM` for a change to a verity file, or one being made one
    /// (whose bytes are being hashed).
    fn no_verity_change(&self, flags: u32) -> Result<()> {
        if flags & ext4::layout::FL_VERITY != 0 || self.fs.verity.enabling(self.ino) {
            return Err(FsError::NotPermitted);
        }
        Ok(())
    }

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
                let target = self.shown_target(&mut fs, &target)?;
                Ok(read_from(&target, offset, buf))
            }
            FileKind::Regular if self.is_verity(&mut fs)? => {
                let flags = Ext4MountFs::flags_of(&mut fs, self.ino)?;
                match self.fs.verity_file(&mut fs, self.ino, flags)? {
                    Some(file) => self.fs.read_verity(&mut fs, &file, self.ino, offset, buf),
                    None => Err(FsError::DeviceError),
                }
            }
            FileKind::Regular => match self.crypt(&mut fs)?.need_key()? {
                None => fs.read(self.ino, offset as u64, buf).map_err(map_err),
                Some(u) => {
                    let bb = fs.block_size().trailing_zeros() as u8;
                    with_blocks(&u, bb, |c| fs.read_crypt(self.ino, offset as u64, buf, c))
                        .map_err(map_err)
                }
            },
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
        self.no_verity_change(flags)?;
        let kind = self.kind(&mut fs)?;
        if flags & FL_APPEND != 0 {
            let size = fs.stat(self.ino).map_err(map_err)?.size;
            if (offset as u64) < size {
                return Err(FsError::NotPermitted);
            }
        }
        match kind {
            FileKind::Dir => Err(FsError::IsDir),
            FileKind::Symlink => {
                // Encrypted, the target is written whole, as `symlink(2)`
                // gives it.
                let target = self.disk_target(&mut fs, buf)?;
                fs.write_symlink(self.ino, offset as u64, &target)
                    .map_err(map_err)?;
                Ok(buf.len())
            }
            FileKind::Regular => match self.crypt(&mut fs)?.need_key()? {
                None => fs.write(self.ino, offset as u64, buf).map_err(map_err),
                Some(u) => {
                    let bb = fs.block_size().trailing_zeros() as u8;
                    with_blocks(&u, bb, |c| fs.write_crypt(self.ino, offset as u64, buf, c))
                        .map_err(map_err)
                }
            },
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
        let mut m = self.fs.metadata_of(&st, bs);
        // `fscrypt_symlink_getattr`: an encrypted symlink's size is that of
        // the target `readlink` gives.
        if st.kind == FileKind::Symlink && st.flags & ext4::layout::FL_ENCRYPT != 0 {
            let disk = fs.read_link(self.ino).map_err(map_err)?;
            if let Ok(t) = self.shown_target(&mut fs, &disk) {
                m.size = t.len();
            }
        }
        Ok(m)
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
            name => {
                let disk = self.disk_name(&mut fs, &on_disk(name), false)?;
                let ino = fs.lookup(self.ino, &disk).map_err(map_err)?;
                return Ok(self.fs.inode_in(&mut fs, ino, self.ino));
            }
        };
        Ok(self.fs.inode(&mut fs, ino))
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        Ok(self.get_entry_with_metadata(id)?.1)
    }

    /// The whole listing, read once: `d_ino` and `d_type` are in the
    /// directory's own entries, and an entry asked by number read the
    /// directory again each time.
    fn entries(&self) -> Option<Result<Arc<dyn rcore_fs::vfs::ListedEntries>>> {
        Some((|| {
            let mut fs = self.lock()?;
            let parent = fs.parent(self.ino).map_err(map_err)?;
            let entries = fs.readdir(self.ino).map_err(map_err)?;
            let mut out = Vec::with_capacity(entries.len() + 2);
            out.push(rcore_fs::vfs::ListedEntry {
                inode: self.ino as usize,
                type_: FileType::Dir,
                name: String::from("."),
            });
            out.push(rcore_fs::vfs::ListedEntry {
                inode: parent as usize,
                type_: FileType::Dir,
                name: String::from(".."),
            });
            let shown_name = self.namer(&mut fs)?;
            for e in entries {
                let shown = shown_name(&e.name_bytes);
                out.push(rcore_fs::vfs::ListedEntry {
                    inode: e.ino as usize,
                    type_: vfs_type(e.kind),
                    name: bytes_to_path(&shown).into_owned(),
                });
            }
            Ok(Arc::new(out) as Arc<dyn rcore_fs::vfs::ListedEntries>)
        })())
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
                let shown = self.shown_name(&mut fs, &e.name_bytes)?;
                Ok((
                    self.fs.metadata_of(&st, bs),
                    bytes_to_path(&shown).into_owned(),
                ))
            }
        }
    }

    fn create2(
        &self,
        name: &str,
        type_: FileType,
        mode: u32,
        data: usize,
    ) -> Result<Arc<dyn INode>> {
        let mut fs = self.lock()?;
        Ext4MountFs::guard_dir(&mut fs, self.ino)?;
        let dir_crypt = self.crypt(&mut fs)?;
        let disk = self.disk_name(&mut fs, &on_disk(name), true)?;
        let kind = ext4_kind(type_);
        let ino = fs
            .create(self.ino, &disk, kind, mode, data as u64)
            .map_err(map_err)?;
        if !dir_crypt.is_plain() {
            if let Err(e) = self.inherit(&mut fs, &dir_crypt, ino, kind) {
                let _ = fs.unlink(self.ino, &disk);
                return Err(e);
            }
        }
        Ok(self.fs.inode_in(&mut fs, ino, self.ino))
    }

    fn unlink(&self, name: &str) -> Result<()> {
        let mut fs = self.lock()?;
        let disk = self.disk_name(&mut fs, &on_disk(name), false)?;
        Ext4MountFs::guard_name(&mut fs, self.ino, &disk)?;
        fs.unlink(self.ino, &disk).map_err(map_err)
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
        // `fscrypt_prepare_link`.
        self.crypt(&mut fs)?.need_key()?;
        self.permits(&mut fs, other.ino)?;
        let disk = self.disk_name(&mut fs, &on_disk(name), true)?;
        fs.link(self.ino, &disk, other.ino).map_err(map_err)
    }

    fn exchange(&self, name: &str, target: &Arc<dyn INode>, target_name: &str) -> Result<()> {
        let target = target
            .downcast_ref::<Ext4MountINode>()
            .ok_or(FsError::NotSameFs)?;
        if !Arc::ptr_eq(&self.fs, &target.fs) {
            return Err(FsError::NotSameFs);
        }
        let mut fs = self.lock()?;
        // `fscrypt_prepare_rename` with `RENAME_EXCHANGE`.
        self.crypt(&mut fs)?.need_key()?;
        target.crypt(&mut fs)?.need_key()?;
        let a = self.disk_name(&mut fs, &on_disk(name), false)?;
        let b = target.disk_name(&mut fs, &on_disk(target_name), false)?;
        Ext4MountFs::guard_name(&mut fs, self.ino, &a)?;
        Ext4MountFs::guard_name(&mut fs, target.ino, &b)?;
        if self.ino != target.ino {
            let ia = fs.lookup(self.ino, &a).map_err(map_err)?;
            let ib = fs.lookup(target.ino, &b).map_err(map_err)?;
            target.permits(&mut fs, ia)?;
            self.permits(&mut fs, ib)?;
        }
        fs.exchange(self.ino, &a, target.ino, &b).map_err(map_err)
    }

    fn move_(&self, old_name: &str, target: &Arc<dyn INode>, new_name: &str) -> Result<()> {
        let target = target
            .downcast_ref::<Ext4MountINode>()
            .ok_or(FsError::NotSameFs)?;
        if !Arc::ptr_eq(&self.fs, &target.fs) {
            return Err(FsError::NotSameFs);
        }
        let mut fs = self.lock()?;
        // `fscrypt_prepare_rename`.
        self.crypt(&mut fs)?.need_key()?;
        target.crypt(&mut fs)?.need_key()?;
        let a = self.disk_name(&mut fs, &on_disk(old_name), false)?;
        let b = target.disk_name(&mut fs, &on_disk(new_name), true)?;
        Ext4MountFs::guard_name(&mut fs, self.ino, &a)?;
        Ext4MountFs::guard_dir(&mut fs, target.ino)?;
        Ext4MountFs::guard_name(&mut fs, target.ino, &b)?;
        if self.ino != target.ino {
            let ia = fs.lookup(self.ino, &a).map_err(map_err)?;
            target.permits(&mut fs, ia)?;
        }
        fs.rename(self.ino, &a, target.ino, &b).map_err(map_err)
    }

    fn resize(&self, len: usize) -> Result<()> {
        let mut fs = self.lock()?;
        Ext4MountFs::no_change(&mut fs, self.ino)?;
        // `fsverity_prepare_setattr`.
        self.no_verity_change(Ext4MountFs::flags_of(&mut fs, self.ino)?)?;
        // `fscrypt_prepare_setattr`: a size change needs the key.
        match self.crypt(&mut fs)?.need_key()? {
            None => fs.truncate(self.ino, len as u64).map_err(map_err),
            Some(u) => {
                let bb = fs.block_size().trailing_zeros() as u8;
                with_blocks(&u, bb, |c| fs.truncate_crypt(self.ino, len as u64, c)).map_err(map_err)
            }
        }
    }

    /// Always: without reading the attributes for a list.
    fn keeps_xattrs(&self) -> bool {
        true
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
        if let Err(e) =
            Ext4MountFs::flags_of(&mut fs, self.ino).and_then(|f| self.no_verity_change(f))
        {
            return Some(Err(e));
        }
        // An encrypted file's partial blocks are zeroed in plaintext first.
        match self.crypt(&mut fs).and_then(|c| c.need_key()) {
            Err(e) => return Some(Err(e)),
            Ok(None) => {}
            Ok(Some(u)) => {
                let bb = fs.block_size().trailing_zeros() as u8;
                let bs = 1u64 << bb;
                let (from, to) = (offset as u64, offset as u64 + len as u64);
                let head = (from, to.min(from.div_ceil(bs) * bs));
                let tail = ((to / bs * bs).max(from), to);
                for (a, b) in [head, tail] {
                    if a < b {
                        if let Err(e) = with_blocks(&u, bb, |c| fs.zero_crypt(self.ino, a, b, c)) {
                            return Some(Err(map_err(e)));
                        }
                    }
                }
            }
        }
        Some(
            fs.punch_hole(self.ino, offset as u64, len as u64)
                .map_err(map_err),
        )
    }

    fn preallocate(&self, offset: usize, len: usize) -> Option<Result<()>> {
        let mut fs = match self.lock() {
            Ok(fs) => fs,
            Err(e) => return Some(Err(e)),
        };
        if let Err(e) =
            Ext4MountFs::flags_of(&mut fs, self.ino).and_then(|f| self.no_verity_change(f))
        {
            return Some(Err(e));
        }
        // Preallocated blocks past the end are unwritten extents; a file
        // with indirect blocks has none, and grows over them instead
        // (`ext4_fallocate_check` refused a range past its end kept by
        // `FALLOC_FL_KEEP_SIZE`).
        let keep_size = !matches!(fs.is_indirect(self.ino), Ok(true));
        Some(
            fs.fallocate(self.ino, offset as u64, len as u64, keep_size)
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

/// The ext4 mounts (by `st_dev`) whose volume has the `encrypt` feature.
static ENCRYPTING: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// Whether the mount with `st_dev` `dev` is an ext4 that encrypts.
pub(super) fn encrypts(dev: usize) -> bool {
    if !ANY_ENCRYPTING.load(Ordering::Relaxed) {
        return false;
    }
    ENCRYPTING.lock().contains(&dev)
}

/// Whether [`ENCRYPTING`] ever had one: the path cache asks at every walk.
static ANY_ENCRYPTING: AtomicBool = AtomicBool::new(false);

pub(super) fn note_encrypting(dev: usize) {
    let mut e = ENCRYPTING.lock();
    if !e.contains(&dev) {
        e.push(dev);
    }
    ANY_ENCRYPTING.store(true, Ordering::Relaxed);
}

/// `fscrypt_file_open`: `ENOKEY` for an encrypted regular file of an ext4
/// whose key is absent.
pub fn fscrypt_file_open(inode: &Arc<dyn INode>) -> crate::error::LxResult<()> {
    let Some(node) = inode.downcast_ref::<Ext4MountINode>() else {
        return Ok(());
    };
    let mut fs = node.fs.locked();
    if node.kind(&mut fs)? != FileKind::Regular {
        return Ok(());
    }
    node.crypt(&mut fs)?.need_key()?;
    Ok(())
}

/// The extents of an ext4 file in `[start, end)`, as FIEMAP reports
/// them: (logical, physical, length, unwritten), bytes.
#[allow(clippy::type_complexity)]
pub(super) fn ext4_extents(
    inode: &Arc<dyn INode>,
    start: u64,
    end: u64,
) -> Option<Result<Vec<(u64, u64, u64, bool)>>> {
    let node = inode.downcast_ref::<Ext4MountINode>()?;
    let mut fs = node.fs.locked();
    Some(
        fs.file_extents(node.ino, start, end)
            .map(|v| {
                v.iter()
                    .map(|e| (e.logical, e.physical, e.length, e.unwritten))
                    .collect()
            })
            .map_err(map_err),
    )
}

/// The disk an ext4 file is on, when its filesystem is on one: `None` for
/// another file, `Some(None)` for a filesystem on a file.
pub(super) fn ext4_disk(inode: &Arc<dyn INode>) -> Option<Option<Arc<dyn BlockScheme>>> {
    let node = inode.downcast_ref::<Ext4MountINode>()?;
    Some(node.fs.disk.clone())
}

pub fn open_ext4(
    backend: &MountBackend,
    read_only: bool,
    rdev: Option<usize>,
) -> Result<Arc<dyn FileSystem>> {
    Ext4MountFs::open(backend, read_only, rdev).map(|fs| fs as Arc<dyn FileSystem>)
}
