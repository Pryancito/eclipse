//! fscrypt on a mounted ext4: which inodes are encrypted, the keys of the
//! ones unlocked, their names and contents through those keys, the names
//! shown in place of the ones that are not ("no-key names"), and the
//! policy ioctls. The master keys are [`super::super::fscrypt`]'s; the
//! formats and the ciphers are the `fscrypt` crate's.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::convert::TryInto;

use ::fscrypt::policy::{Context, FsLimits, Policy, CONTEXT_MAX, POLICY_V1, POLICY_V2};
use ::fscrypt::{names, InodeKey, KeyRole};
use ext4::{Ext4, FileKind};
use kernel_hal::user::{UserInPtr, UserOutPtr};
use lock::Mutex;
use rcore_fs::vfs::{FsError, Result};

use super::super::fscrypt::{self as keys, FsKeys, Master};
use super::super::File;
use super::{map_err, Ext4MountFs, Ext4MountINode};
use crate::error::{LxError, LxResult};

const ENOKEY: i32 = 126;
const EUCLEAN: i32 = 117;
const EXDEV: i32 = 18;
/// `EXT4_FEATURE_COMPAT_STABLE_INODES`.
const COMPAT_STABLE_INODES: u32 = 0x800;
const S_FEATURE_COMPAT: usize = 0x5c;
/// `EXT4_NAME_LEN`.
const NAME_MAX: usize = 255;

pub(super) fn enokey() -> FsError {
    FsError::Errno(ENOKEY)
}

/// The key of one unlocked inode.
pub(super) struct Unlocked {
    pub key: InodeKey,
    pub ctx: Context,
    master: Option<Arc<Master>>,
}

impl Drop for Unlocked {
    fn drop(&mut self) {
        if let Some(m) = &self.master {
            m.put_inode();
        }
    }
}

/// What a mount keeps for fscrypt.
#[derive(Default)]
#[allow(clippy::type_complexity)]
pub(super) struct CryptState {
    pub keys: FsKeys,
    /// The unlocked inodes, by number, while an inode object of theirs
    /// lives (or until their master key is removed).
    open: Mutex<BTreeMap<u64, Arc<Unlocked>>>,
    /// Past how many entries of `open` the unheld ones are let go: twice
    /// what the last trim kept, so a trim is not a scan per release.
    trim_at: core::sync::atomic::AtomicUsize,
    /// For a directory read without its key: each entry's no-key name and
    /// the name on the disk, as the last full read found them. A name
    /// added (`disk_name` for a new one) drops its directory's; a name
    /// taken away leaves one the lookup then misses.
    nokey: Mutex<BTreeMap<u64, Arc<BTreeMap<Vec<u8>, Vec<u8>>>>>,
}

/// How an inode stands.
pub(super) enum Crypt {
    Plain,
    /// Encrypted, its key absent.
    Locked(Context),
    Open(Arc<Unlocked>),
}

impl Crypt {
    pub fn is_plain(&self) -> bool {
        matches!(self, Crypt::Plain)
    }

    /// The key, or `ENOKEY` for a locked inode (`fscrypt_require_key`).
    pub fn need_key(&self) -> Result<Option<Arc<Unlocked>>> {
        match self {
            Crypt::Plain => Ok(None),
            Crypt::Locked(_) => Err(enokey()),
            Crypt::Open(u) => Ok(Some(u.clone())),
        }
    }

    fn policy(&self) -> Option<Policy> {
        match self {
            Crypt::Plain => None,
            Crypt::Locked(c) => Some(c.policy),
            Crypt::Open(u) => Some(u.ctx.policy),
        }
    }
}

fn block_bits(fs: &Ext4) -> u8 {
    fs.block_size().trailing_zeros() as u8
}

fn limits(fs: &Ext4) -> FsLimits {
    let sb = fs.superblock();
    let compat = u32::from_le_bytes(
        sb[S_FEATURE_COMPAT..S_FEATURE_COMPAT + 4]
            .try_into()
            .unwrap(),
    );
    FsLimits {
        block_bits: block_bits(fs),
        stable_32bit_inodes: compat & COMPAT_STABLE_INODES != 0,
        lblk_bits: 32,
        subblock_data_units: true,
    }
}

/// An ext4 `Crypt` of the inode's blocks: each block is
/// `1 << (block_bits - du_bits)` data units.
pub(super) fn with_blocks<R>(u: &Unlocked, bb: u8, f: impl FnOnce(&ext4::Crypt) -> R) -> R {
    let shift = bb - u.key.du_bits;
    let enc = |lblk: u64, b: &mut [u8]| u.key.encrypt_units(lblk << shift, b);
    let dec = |lblk: u64, b: &mut [u8]| u.key.decrypt_units(lblk << shift, b);
    f(&ext4::Crypt {
        enc: &enc,
        dec: &dec,
    })
}

impl Ext4MountFs {
    /// How `ino` stands, its key set up if it can be (`fscrypt_get_encryption_info`).
    pub(super) fn crypt_of(&self, fs: &mut Ext4, ino: u64) -> Result<Crypt> {
        if !fs.is_encrypted(ino).map_err(map_err)? {
            return Ok(Crypt::Plain);
        }
        if let Some(u) = self.crypt.open.lock().get(&ino) {
            return Ok(Crypt::Open(u.clone()));
        }
        let raw = fs
            .get_context(ino)
            .map_err(map_err)?
            .ok_or(FsError::Errno(EUCLEAN))?;
        let ctx = Context::parse(&raw).ok_or(FsError::Errno(EUCLEAN))?;
        let role = match fs.stat(ino).map_err(map_err)?.kind {
            FileKind::Regular => KeyRole::Contents,
            _ => KeyRole::Names,
        };
        // A v2 key from the table; a v1 key from the table, else from the
        // keyrings of whoever asks (not counted: no table entry).
        let found = match &ctx.policy {
            Policy::V2 { identifier, .. } => self
                .crypt
                .keys
                .v2_secret(identifier)
                .map(|(m, s)| (Some(m), s)),
            Policy::V1 { descriptor, .. } => match self.crypt.keys.v1_secret(descriptor) {
                Some((m, s)) => Some((Some(m), s)),
                None => keys::keyring_v1_key(descriptor, "ext4").map(|s| (None, s)),
            },
        };
        let Some((master, mut secret)) = found else {
            return Ok(Crypt::Locked(ctx));
        };
        let key = InodeKey::new(&secret, &ctx, role, ino, &fs.uuid(), block_bits(fs));
        secret.iter_mut().for_each(|b| *b = 0);
        let Some(key) = key else {
            // A mode this kernel lacks, or a key too short for it.
            return Ok(Crypt::Locked(ctx));
        };
        if let Some(m) = &master {
            m.get_inode();
        }
        let u = Arc::new(Unlocked { key, ctx, master });
        self.crypt.open.lock().insert(ino, u.clone());
        Ok(Crypt::Open(u))
    }

    /// The last object of `ino` went: its key goes with it.
    /// No object holds `ino` any more. Its key stays, as an inode with its
    /// key stays in Linux's inode cache until a key removal evicts it (a
    /// closed file of a key removed while busy still counts, and a v1 key
    /// revoked in its keyring still opens what was opened): only past
    /// [`KEPT_UNHELD`] keys are the unheld ones dropped.
    pub(super) fn crypt_release(&self, _ino: u64) {
        use core::sync::atomic::Ordering::Relaxed;
        let mut open = self.crypt.open.lock();
        if open.len() <= self.crypt.trim_at.load(Relaxed).max(KEPT_UNHELD) {
            return;
        }
        let mut gone = Vec::new();
        {
            let live = self.live.lock();
            open.retain(|ino, u| {
                let keep = live.contains_key(ino);
                if !keep {
                    gone.push(u.clone());
                }
                keep
            });
        }
        self.crypt.trim_at.store(open.len() * 2, Relaxed);
        drop(open);
        drop(gone);
        self.crypt.keys.prune();
    }

    /// The key kept for inode `ino`, gone: the inode was freed, or has a
    /// new context.
    pub(super) fn forget_unlocked(&self, ino: u64) {
        let gone = self.crypt.open.lock().remove(&ino);
        drop(gone);
    }

    /// Drop the keys `master` unlocked of inodes no object holds; how many
    /// are still held.
    fn evict(&self, master: &Arc<Master>) -> usize {
        let live = self.live.lock().clone();
        let mut open = self.crypt.open.lock();
        let mut gone = Vec::new();
        open.retain(|ino, u| {
            let of_it = u.master.as_ref().is_some_and(|m| Arc::ptr_eq(m, master));
            if of_it && !live.contains_key(ino) {
                gone.push(u.clone());
                false
            } else {
                true
            }
        });
        let busy = open
            .values()
            .filter(|u| u.master.as_ref().is_some_and(|m| Arc::ptr_eq(m, master)))
            .count();
        drop(open);
        drop(gone);
        busy
    }

    /// The context a new inode in directory `dir` (of `dir_crypt`) gets:
    /// the same policy, a fresh nonce (`fscrypt_prepare_new_inode`).
    pub(super) fn new_context(dir_crypt: &Crypt) -> Option<Context> {
        let policy = dir_crypt.policy()?;
        let mut nonce = [0u8; 16];
        kernel_hal::rand::fill_random(&mut nonce);
        Some(Context { policy, nonce })
    }
}

/// How many unlocked inodes no object holds are kept before they are let go.
const KEPT_UNHELD: usize = 4096;

/// How many directories' no-key names are kept at once.
const NOKEY_DIRS: usize = 16;

impl Ext4MountINode {
    /// How this inode stands.
    pub(super) fn crypt(&self, fs: &mut Ext4) -> Result<Crypt> {
        self.fs.crypt_of(fs, self.ino)
    }

    /// The name `name` of this directory has on the disk: itself, or
    /// encrypted; for a locked directory the entry the no-key name stands
    /// for (`EntryNotFound` if none; `create` refuses with `ENOKEY`).
    pub(super) fn disk_name(&self, fs: &mut Ext4, name: &[u8], create: bool) -> Result<Vec<u8>> {
        let crypt = self.crypt(fs)?;
        if create && !crypt.is_plain() {
            self.fs.crypt.nokey.lock().remove(&self.ino);
        }
        match crypt {
            Crypt::Plain => Ok(name.to_vec()),
            Crypt::Open(u) => {
                let pad = u.ctx.policy.name_padding();
                names::encrypt(&u.key, name, pad, NAME_MAX).ok_or(FsError::NameTooLong)
            }
            Crypt::Locked(_) if create => Err(enokey()),
            Crypt::Locked(_) => {
                let nk = names::NoKey::parse(name).ok_or(FsError::EntryNotFound)?;
                let kept = self.fs.crypt.nokey.lock().get(&self.ino).cloned();
                let index = match kept {
                    Some(i) => i,
                    None => {
                        // Every lookup a read of the whole directory made
                        // `rm -r` of one of thousands of names quadratic.
                        let entries = fs.readdir(self.ino).map_err(map_err)?;
                        let i: BTreeMap<Vec<u8>, Vec<u8>> = entries
                            .into_iter()
                            .map(|e| (names::nokey_name(&e.name_bytes, 0, 0), e.name_bytes))
                            .collect();
                        let i = Arc::new(i);
                        let mut all = self.fs.crypt.nokey.lock();
                        if all.len() >= NOKEY_DIRS {
                            all.clear();
                        }
                        all.insert(self.ino, i.clone());
                        i
                    }
                };
                if let Some(d) = index.get(name) {
                    return Ok(d.clone());
                }
                // A no-key name spelled otherwise than readdir gives it.
                index
                    .values()
                    .find(|n| nk.matches(n))
                    .cloned()
                    .ok_or(FsError::EntryNotFound)
            }
        }
    }

    /// The name shown for the entry `disk` of this directory.
    /// `shown_name` for every name of one listing: the key looked up once.
    pub(super) fn namer(&self, fs: &mut Ext4) -> Result<impl Fn(&[u8]) -> Vec<u8>> {
        let c = self.crypt(fs)?;
        Ok(move |disk: &[u8]| match &c {
            Crypt::Plain => disk.to_vec(),
            Crypt::Open(u) => {
                names::decrypt(&u.key, disk).unwrap_or_else(|| names::nokey_name(disk, 0, 0))
            }
            Crypt::Locked(_) => names::nokey_name(disk, 0, 0),
        })
    }

    pub(super) fn shown_name(&self, fs: &mut Ext4, disk: &[u8]) -> Result<Vec<u8>> {
        Ok(match self.crypt(fs)? {
            Crypt::Plain => disk.to_vec(),
            Crypt::Open(u) => {
                names::decrypt(&u.key, disk).unwrap_or_else(|| names::nokey_name(disk, 0, 0))
            }
            Crypt::Locked(_) => names::nokey_name(disk, 0, 0),
        })
    }

    /// `fscrypt_has_permitted_context(self, child)`: what an encrypted
    /// directory may hold (a link or rename into it is `EXDEV` otherwise).
    pub(super) fn permits(&self, fs: &mut Ext4, child: u64) -> Result<()> {
        let mine = self.crypt(fs)?;
        let Some(p) = mine.policy() else {
            return Ok(());
        };
        let kind = fs.stat(child).map_err(map_err)?.kind;
        if !matches!(kind, FileKind::Regular | FileKind::Dir | FileKind::Symlink) {
            return Ok(());
        }
        match self.fs.crypt_of(fs, child)?.policy() {
            Some(q) if q == p => Ok(()),
            _ => Err(FsError::Errno(EXDEV)),
        }
    }

    /// Give a new inode of this (encrypted) directory its context.
    pub(super) fn inherit(
        &self,
        fs: &mut Ext4,
        dir_crypt: &Crypt,
        child: u64,
        kind: FileKind,
    ) -> Result<()> {
        if !matches!(kind, FileKind::Regular | FileKind::Dir | FileKind::Symlink) {
            return Ok(());
        }
        if let Some(ctx) = Ext4MountFs::new_context(dir_crypt) {
            fs.set_context(child, &ctx.to_bytes()).map_err(map_err)?;
            // A key kept for an inode that had this number before (unlinked
            // and freed): not this one's.
            self.fs.forget_unlocked(child);
        }
        Ok(())
    }

    /// The target of this symlink as shown: decrypted, or the no-key form.
    pub(super) fn shown_target(&self, fs: &mut Ext4, disk: &[u8]) -> Result<Vec<u8>> {
        let crypt = self.crypt(fs)?;
        if crypt.is_plain() {
            return Ok(disk.to_vec());
        }
        let ct = names::symlink_from_disk(disk).ok_or(FsError::Errno(EUCLEAN))?;
        if ct.len() < 16 {
            return Err(FsError::Errno(EUCLEAN));
        }
        Ok(match crypt {
            Crypt::Open(u) => names::decrypt(&u.key, ct).ok_or(FsError::Errno(EUCLEAN))?,
            _ => names::nokey_name(ct, 0, 0),
        })
    }

    /// The target of a new symlink as the disk keeps it.
    pub(super) fn disk_target(&self, fs: &mut Ext4, target: &[u8]) -> Result<Vec<u8>> {
        match self.crypt(fs)? {
            Crypt::Plain => Ok(target.to_vec()),
            Crypt::Locked(_) => Err(enokey()),
            Crypt::Open(u) => {
                // `fscrypt_prepare_symlink`: the ciphertext, its length
                // and a NUL fit in a block.
                let max = fs.block_size() - 3;
                if target.len() > max {
                    return Err(FsError::NameTooLong);
                }
                let pad = u.ctx.policy.name_padding();
                let ct = names::encrypt(&u.key, target, pad, max).ok_or(FsError::NameTooLong)?;
                Ok(names::symlink_to_disk(&ct))
            }
        }
    }
}

/// The calling process, as the ioctls need it.
pub struct IoctlCaller {
    pub fsuid: u32,
    pub sys_admin: bool,
    pub fowner: bool,
    /// The file is on a read-only mount (`mnt_want_write_file`).
    pub read_only: bool,
}

/// The fscrypt ioctls on a file of a mounted ext4; None for another file
/// or ioctl.
pub fn ext4_fscrypt_ioctl(
    file: &File,
    cmd: u32,
    arg: usize,
    who: &IoctlCaller,
) -> Option<LxResult<usize>> {
    if !keys::is_fscrypt_ioctl(cmd) {
        return None;
    }
    let inode = file.inode();
    let node = inode.downcast_ref::<Ext4MountINode>()?;
    Some(policy_ioctl(file, node, cmd, arg, who))
}

fn lx(e: FsError) -> LxError {
    LxError::from(e)
}

fn policy_ioctl(
    file: &File,
    node: &Ext4MountINode,
    cmd: u32,
    arg: usize,
    who: &IoctlCaller,
) -> LxResult<usize> {
    let mut c = keys::Caller {
        fsuid: who.fsuid,
        sys_admin: who.sys_admin,
        fowner: who.fowner,
        keys: keys::current_key_caller(),
    };
    if matches!(
        cmd,
        keys::FS_IOC_REMOVE_ENCRYPTION_KEY | keys::FS_IOC_REMOVE_ENCRYPTION_KEY_ALL_USERS
    ) {
        // `try_to_lock_encrypted_files`: what is written goes to the disk
        // with the key before the key goes.
        let fs: Arc<dyn rcore_fs::vfs::FileSystem> = node.fs.clone();
        let _ = super::super::sync_page_cache(Some(&fs));
        let _ = fs.sync();
        // `shrink_dcache_sb`: cached paths would hold the inodes for ever.
        let me = node.fs.clone();
        super::super::dcache::forget_where(&|i| {
            i.downcast_ref::<Ext4MountINode>()
                .is_some_and(|n| Arc::ptr_eq(&n.fs, &me))
        });
    }
    if matches!(
        cmd,
        keys::FS_IOC_ADD_ENCRYPTION_KEY
            | keys::FS_IOC_REMOVE_ENCRYPTION_KEY
            | keys::FS_IOC_REMOVE_ENCRYPTION_KEY_ALL_USERS
    ) {
        // Names under the key read otherwise now, and were cached as
        // missing, or as they were.
        super::super::dcache::invalidate();
    }
    let mount = node.fs.clone();
    if let Some(r) = keys::key_ioctl(&mount.crypt.keys, cmd, arg, &mut c, &|m| mount.evict(m)) {
        return r;
    }
    let _ = file;
    let mut fs = node.lock().map_err(lx)?;
    match cmd {
        keys::FS_IOC_SET_ENCRYPTION_POLICY => {
            let version = UserInPtr::<u8>::from(arg).read()?;
            let size = match version {
                POLICY_V1 => ::fscrypt::policy::POLICY_V1_SIZE,
                POLICY_V2 => ::fscrypt::policy::POLICY_V2_SIZE,
                _ => return Err(LxError::EINVAL),
            };
            let bytes = UserInPtr::<u8>::from(arg).read_array(size)?;
            let policy = Policy::from_user(&bytes).map_err(|_| LxError::EINVAL)?;
            if !fs.has_feature_encrypt() {
                return Err(LxError::EOPNOTSUPP);
            }
            let st = fs.stat(node.ino).map_err(map_err).map_err(lx)?;
            if st.uid != who.fsuid && !who.fowner {
                return Err(LxError::EACCES);
            }
            if who.read_only {
                return Err(LxError::EROFS);
            }
            if let Some(raw) = fs.get_context(node.ino).map_err(map_err).map_err(lx)? {
                return match Context::parse(&raw) {
                    Some(c) if c.policy == policy => Ok(0),
                    _ => Err(LxError::EEXIST),
                };
            }
            if st.kind != FileKind::Dir {
                return Err(LxError::ENOTDIR);
            }
            if !fs
                .readdir(node.ino)
                .map_err(map_err)
                .map_err(lx)?
                .iter()
                .all(|e| e.name == "." || e.name == "..")
            {
                return Err(LxError::ENOTEMPTY);
            }
            if !policy.supported(&limits(&fs)) {
                return Err(LxError::EINVAL);
            }
            if let Policy::V2 { identifier, .. } = &policy {
                mount.crypt.keys.verify_added(identifier, &c)?;
            }
            let mut nonce = [0u8; 16];
            kernel_hal::rand::fill_random(&mut nonce);
            let ctx = Context { policy, nonce };
            fs.set_context(node.ino, &ctx.to_bytes())
                .map_err(map_err)
                .map_err(lx)?;
            mount.forget_unlocked(node.ino);
            super::note_encrypting(mount.dev);
            Ok(0)
        }
        keys::FS_IOC_GET_ENCRYPTION_POLICY
        | keys::FS_IOC_GET_ENCRYPTION_POLICY_EX
        | keys::FS_IOC_GET_ENCRYPTION_NONCE => {
            let ctx = match fs.get_context(node.ino).map_err(map_err).map_err(lx)? {
                None if !fs.is_encrypted(node.ino).map_err(map_err).map_err(lx)? => {
                    return Err(LxError::ENODATA)
                }
                None => return Err(LxError::EINVAL),
                Some(raw) if raw.len() > CONTEXT_MAX => return Err(LxError::EINVAL),
                Some(raw) => Context::parse(&raw).ok_or(LxError::EINVAL)?,
            };
            match cmd {
                keys::FS_IOC_GET_ENCRYPTION_NONCE => {
                    UserOutPtr::<u8>::from(arg).write_array(&ctx.nonce)?;
                }
                keys::FS_IOC_GET_ENCRYPTION_POLICY => {
                    if ctx.policy.version() != POLICY_V1 {
                        return Err(LxError::EINVAL);
                    }
                    UserOutPtr::<u8>::from(arg).write_array(&ctx.policy.to_user())?;
                }
                _ => {
                    let size = UserInPtr::<u64>::from(arg).read()?;
                    let p = ctx.policy.to_user();
                    if size < p.len() as u64 {
                        return Err(LxError::EOVERFLOW);
                    }
                    UserOutPtr::<u64>::from(arg).write(p.len() as u64)?;
                    UserOutPtr::<u8>::from(arg + 8).write_array(&p)?;
                }
            }
            Ok(0)
        }
        // The salt of e4crypt's passphrases: not kept by this code.
        _ => Err(LxError::ENOTTY),
    }
}
