//! The master keys of fscrypt, one table per mounted filesystem (Linux's
//! `sb->s_master_keys`, `fs/crypto/keyring.c`), and the key ioctls that
//! change it: `FS_IOC_ADD_ENCRYPTION_KEY`, `FS_IOC_REMOVE_ENCRYPTION_KEY`
//! (and `_ALL_USERS`) and `FS_IOC_GET_ENCRYPTION_KEY_STATUS`.
//!
//! A v2 key is named by its identifier (an HKDF of the key) and remembers
//! the users who added it: each user's claim is charged to that user's key
//! quota, as Linux's `.fscrypt` user keys are, and the key goes only when
//! its last claim does. A v1 key is named by the descriptor the caller
//! chose; only `CAP_SYS_ADMIN` adds or removes those. Keys in the process
//! keyrings (`fscrypt:<descriptor>`, type `logon`) are v1's older way, and
//! are looked up by [`keyring_v1_key`].
//!
//! Removing a key wipes it, and then the inodes unlocked with it lose
//! their keys, save those still in use: until they go the key is
//! "incompletely removed", and removing it again tries again.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::convert::TryInto;

use kernel_hal::user::{UserInPtr, UserOutPtr};
use lock::Mutex;

use crate::error::{LxError, LxResult};
use crate::process::keys::{self, Payload, QuotaCharge};

pub const FS_IOC_SET_ENCRYPTION_POLICY: u32 = 0x800c_6613;
pub const FS_IOC_GET_ENCRYPTION_PWSALT: u32 = 0x4010_6614;
pub const FS_IOC_GET_ENCRYPTION_POLICY: u32 = 0x400c_6615;
pub const FS_IOC_GET_ENCRYPTION_POLICY_EX: u32 = 0xc009_6616;
pub const FS_IOC_ADD_ENCRYPTION_KEY: u32 = 0xc050_6617;
pub const FS_IOC_REMOVE_ENCRYPTION_KEY: u32 = 0xc040_6618;
pub const FS_IOC_REMOVE_ENCRYPTION_KEY_ALL_USERS: u32 = 0xc040_6619;
pub const FS_IOC_GET_ENCRYPTION_KEY_STATUS: u32 = 0xc080_661a;
pub const FS_IOC_GET_ENCRYPTION_NONCE: u32 = 0x8010_661b;

/// Whether `cmd` is one of the fscrypt ioctls.
pub fn is_fscrypt_ioctl(cmd: u32) -> bool {
    matches!(
        cmd,
        FS_IOC_SET_ENCRYPTION_POLICY
            | FS_IOC_GET_ENCRYPTION_PWSALT
            | FS_IOC_GET_ENCRYPTION_POLICY
            | FS_IOC_GET_ENCRYPTION_POLICY_EX
            | FS_IOC_ADD_ENCRYPTION_KEY
            | FS_IOC_REMOVE_ENCRYPTION_KEY
            | FS_IOC_REMOVE_ENCRYPTION_KEY_ALL_USERS
            | FS_IOC_GET_ENCRYPTION_KEY_STATUS
            | FS_IOC_GET_ENCRYPTION_NONCE
    )
}

const SPEC_DESCRIPTOR: u32 = 1;
const SPEC_IDENTIFIER: u32 = 2;
const SPEC_SIZE: usize = 40;

const STATUS_ABSENT: u32 = 1;
const STATUS_PRESENT: u32 = 2;
const STATUS_INCOMPLETELY_REMOVED: u32 = 3;
const STATUS_FLAG_ADDED_BY_SELF: u32 = 1;
const REMOVAL_FILES_BUSY: u32 = 1;
const REMOVAL_OTHER_USERS: u32 = 2;

/// What names a master key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spec {
    Descriptor([u8; 8]),
    Identifier([u8; 16]),
}

impl Spec {
    /// `struct fscrypt_key_specifier`; `EINVAL` for a bad type or a
    /// reserved field set (`valid_key_spec`).
    fn parse(b: &[u8]) -> LxResult<Self> {
        let kind = u32::from_le_bytes(b[..4].try_into().unwrap());
        if b[4..8] != [0; 4] {
            return Err(LxError::EINVAL);
        }
        match kind {
            SPEC_DESCRIPTOR => Ok(Spec::Descriptor(b[8..16].try_into().unwrap())),
            SPEC_IDENTIFIER => Ok(Spec::Identifier(b[8..24].try_into().unwrap())),
            _ => Err(LxError::EINVAL),
        }
    }
}

/// The calling process, as these ioctls need it.
pub struct Caller {
    pub fsuid: u32,
    pub sys_admin: bool,
    pub fowner: bool,
    /// Its keyrings, for a key added by its serial (`key_id`).
    pub keys: Option<keys::Caller>,
}

/// One master key of a filesystem.
pub struct Master {
    pub spec: Spec,
    state: Mutex<State>,
}

struct State {
    /// The raw key; None once removed (`mk_present` false).
    secret: Option<Vec<u8>>,
    /// The users who added a v2 key, each with what it is charged.
    users: Vec<(u32, QuotaCharge)>,
    /// Inodes whose keys came from this one and are still held.
    inodes: usize,
}

impl Drop for State {
    fn drop(&mut self) {
        if let Some(s) = &mut self.secret {
            s.iter_mut().for_each(|b| *b = 0);
        }
    }
}

impl Master {
    /// A copy of the key, None if it was removed.
    pub fn secret(&self) -> Option<Vec<u8>> {
        self.state.lock().secret.clone()
    }

    /// Count an inode that took its key from this one ([`Self::put_inode`]
    /// when it lets the key go).
    pub fn get_inode(&self) {
        self.state.lock().inodes += 1;
    }

    pub fn put_inode(&self) {
        let mut s = self.state.lock();
        s.inodes = s.inodes.saturating_sub(1);
    }

    fn has_user(&self, uid: u32) -> bool {
        self.state.lock().users.iter().any(|(u, _)| *u == uid)
    }
}

/// The master keys of one filesystem.
#[derive(Default)]
pub struct FsKeys {
    keys: Mutex<Vec<Arc<Master>>>,
}

impl FsKeys {
    pub fn find(&self, spec: &Spec) -> Option<Arc<Master>> {
        self.keys.lock().iter().find(|m| m.spec == *spec).cloned()
    }

    /// The key a v2 policy names, while it is present.
    pub fn v2_secret(&self, id: &[u8; 16]) -> Option<(Arc<Master>, Vec<u8>)> {
        let m = self.find(&Spec::Identifier(*id))?;
        let s = m.secret()?;
        Some((m, s))
    }

    /// A v1 key added through the ioctl, while it is present.
    pub fn v1_secret(&self, desc: &[u8; 8]) -> Option<(Arc<Master>, Vec<u8>)> {
        let m = self.find(&Spec::Descriptor(*desc))?;
        let s = m.secret()?;
        Some((m, s))
    }

    /// Forget keys that are removed and no inode holds any more.
    pub fn prune(&self) {
        self.keys.lock().retain(|m| {
            let s = m.state.lock();
            s.secret.is_some() || s.inodes > 0
        });
    }

    /// `fscrypt_verify_key_added`: setting a v2 policy needs its key added
    /// by the caller (or `CAP_FOWNER`), else `ENOKEY`.
    pub fn verify_added(&self, id: &[u8; 16], c: &Caller) -> LxResult<()> {
        match self.find(&Spec::Identifier(*id)) {
            Some(m) if m.has_user(c.fsuid) => Ok(()),
            _ if c.fowner => Ok(()),
            _ => Err(LxError::ENOKEY),
        }
    }

    /// `add_master_key`.
    fn add(&self, spec: Spec, secret: Vec<u8>, uid: u32) -> LxResult<()> {
        let mut keys = self.keys.lock();
        let m = match keys.iter().find(|m| m.spec == spec) {
            Some(m) => m.clone(),
            None => {
                let m = Arc::new(Master {
                    spec,
                    state: Mutex::new(State {
                        secret: None,
                        users: Vec::new(),
                        inodes: 0,
                    }),
                });
                keys.push(m.clone());
                m
            }
        };
        let mut s = m.state.lock();
        if let Spec::Identifier(id) = spec {
            if !s.users.iter().any(|(u, _)| *u == uid) {
                // `key_type_fscrypt_user`: its description and the most a
                // raw key holds, charged to the user who adds the key.
                let desc = alloc::format!("{}.uid.{}", hex(&id), uid);
                let charge = keys::charge_quota(uid, desc.len() + 1 + 64);
                match charge {
                    Ok(c) => s.users.push((uid, c)),
                    Err(e) => {
                        let fresh = s.secret.is_none() && s.users.is_empty() && s.inodes == 0;
                        drop(s);
                        if fresh {
                            keys.retain(|k| !Arc::ptr_eq(k, &m));
                        }
                        return Err(e);
                    }
                }
            }
        }
        if s.secret.is_none() {
            s.secret = Some(secret);
        }
        Ok(())
    }

    /// `do_remove_key`; `evict` drops the keys of the inodes unlocked by
    /// the master key that are not in use and says how many still are.
    fn remove(
        &self,
        spec: Spec,
        uid: u32,
        all_users: bool,
        evict: &dyn Fn(&Arc<Master>) -> usize,
    ) -> LxResult<u32> {
        let m = self.find(&spec).ok_or(LxError::ENOKEY)?;
        let mut flags = 0;
        let (was_present, had_inodes);
        {
            let mut s = m.state.lock();
            if !s.users.is_empty() {
                if all_users {
                    s.users.clear();
                } else {
                    let at = s
                        .users
                        .iter()
                        .position(|(u, _)| *u == uid)
                        .ok_or(LxError::ENOKEY)?;
                    s.users.remove(at);
                }
                if !s.users.is_empty() {
                    return Ok(REMOVAL_OTHER_USERS);
                }
            }
            was_present = s.secret.is_some();
            had_inodes = s.inodes > 0;
            if let Some(mut k) = s.secret.take() {
                k.iter_mut().for_each(|b| *b = 0);
            }
        }
        let busy = evict(&m);
        if busy > 0 {
            flags |= REMOVAL_FILES_BUSY;
        } else if !was_present && !had_inodes {
            // Neither the key nor anything it unlocked was there.
            self.prune();
            return Err(LxError::ENOKEY);
        }
        self.prune();
        Ok(flags)
    }

    /// `fscrypt_ioctl_get_key_status`: (status, flags, user count).
    fn status(&self, spec: &Spec, uid: u32) -> (u32, u32, u32) {
        let Some(m) = self.find(spec) else {
            return (STATUS_ABSENT, 0, 0);
        };
        let s = m.state.lock();
        if s.secret.is_none() {
            let st = if s.inodes > 0 {
                STATUS_INCOMPLETELY_REMOVED
            } else {
                STATUS_ABSENT
            };
            return (st, 0, 0);
        }
        let mut flags = 0;
        if s.users.iter().any(|(u, _)| *u == uid) {
            flags |= STATUS_FLAG_ADDED_BY_SELF;
        }
        (STATUS_PRESENT, flags, s.users.len() as u32)
    }
}

fn hex(b: &[u8]) -> String {
    use core::fmt::Write;
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        let _ = write!(s, "{:02x}", x);
    }
    s
}

/// The key ioctls, on any file of a filesystem with the key table `keys`;
/// `evict` as for [`FsKeys::remove`]. None for another ioctl.
pub fn key_ioctl(
    keys: &FsKeys,
    cmd: u32,
    arg: usize,
    c: &mut Caller,
    evict: &dyn Fn(&Arc<Master>) -> usize,
) -> Option<LxResult<usize>> {
    Some(match cmd {
        FS_IOC_ADD_ENCRYPTION_KEY => add_key(keys, arg, c),
        FS_IOC_REMOVE_ENCRYPTION_KEY => remove_key(keys, arg, c, false, evict),
        FS_IOC_REMOVE_ENCRYPTION_KEY_ALL_USERS => {
            if !c.sys_admin {
                Err(LxError::EACCES)
            } else {
                remove_key(keys, arg, c, true, evict)
            }
        }
        FS_IOC_GET_ENCRYPTION_KEY_STATUS => key_status(keys, arg, c),
        _ => return None,
    })
}

/// `struct fscrypt_add_key_arg`: the specifier, `raw_size`, `key_id`,
/// `flags`, 7 reserved words, then the raw key.
fn add_key(keys: &FsKeys, arg: usize, c: &mut Caller) -> LxResult<usize> {
    const HEAD: usize = SPEC_SIZE + 4 * 10;
    let head = UserInPtr::<u8>::from(arg).read_array(HEAD)?;
    let mut spec = Spec::parse(&head[..SPEC_SIZE])?;
    let word = |i: usize| {
        u32::from_le_bytes(
            head[SPEC_SIZE + 4 * i..SPEC_SIZE + 4 * i + 4]
                .try_into()
                .unwrap(),
        )
    };
    let (raw_size, key_id, flags) = (word(0) as usize, word(1), word(2));
    if head[SPEC_SIZE + 12..HEAD].iter().any(|&b| b != 0) {
        return Err(LxError::EINVAL);
    }
    if matches!(spec, Spec::Descriptor(_)) && !c.sys_admin {
        return Err(LxError::EACCES);
    }
    // Hardware-wrapped keys need inline encryption hardware, which there
    // is none of: refused as a kernel without it refuses them.
    if flags != 0 {
        return Err(if flags & !1 != 0 || matches!(spec, Spec::Descriptor(_)) {
            LxError::EINVAL
        } else {
            LxError::EOPNOTSUPP
        });
    }
    let secret = if key_id != 0 {
        if raw_size != 0 {
            return Err(LxError::EINVAL);
        }
        provisioning_key(key_id, &spec, c)?
    } else {
        if !(fscrypt::MIN_KEY_SIZE..=fscrypt::MAX_KEY_SIZE).contains(&raw_size) {
            return Err(LxError::EINVAL);
        }
        UserInPtr::<u8>::from(arg + HEAD).read_array(raw_size)?
    };
    if let Spec::Identifier(_) = spec {
        spec = Spec::Identifier(fscrypt::key_identifier(&secret));
    }
    keys.add(spec, secret, c.fsuid)?;
    if let Spec::Identifier(id) = spec {
        UserOutPtr::<u8>::from(arg + 8).write_array(&id)?;
    }
    Ok(0)
}

/// `get_keyring_key`: the raw key of a `fscrypt-provisioning` key the
/// caller may search, made for the same kind of specifier.
fn provisioning_key(serial: u32, spec: &Spec, c: &mut Caller) -> LxResult<Vec<u8>> {
    let kc = c.keys.as_mut().ok_or(LxError::ENOKEY)?;
    let (key, _) = kc.lookup(serial as i32, keys::PLAIN, Some(keys::KeyNeed::Search))?;
    if key.type_name() != "fscrypt-provisioning" {
        return Err(LxError::EKEYREJECTED);
    }
    let want = match spec {
        Spec::Descriptor(_) => SPEC_DESCRIPTOR,
        Spec::Identifier(_) => SPEC_IDENTIFIER,
    };
    key.with_payload(|p| match p {
        Payload::Bytes(b) if b.len() > 8 => {
            let kind = u32::from_le_bytes(b[..4].try_into().unwrap());
            let flags = u32::from_le_bytes(b[4..8].try_into().unwrap());
            if kind != want || flags != 0 {
                Err(LxError::EKEYREJECTED)
            } else {
                Ok(b[8..].to_vec())
            }
        }
        _ => Err(LxError::EKEYREJECTED),
    })
}

/// `struct fscrypt_remove_key_arg`: the specifier, the status flags out,
/// 5 reserved words.
fn remove_key(
    keys: &FsKeys,
    arg: usize,
    c: &Caller,
    all: bool,
    evict: &dyn Fn(&Arc<Master>) -> usize,
) -> LxResult<usize> {
    let a = UserInPtr::<u8>::from(arg).read_array(SPEC_SIZE + 24)?;
    let spec = Spec::parse(&a[..SPEC_SIZE])?;
    if a[SPEC_SIZE + 4..].iter().any(|&b| b != 0) {
        return Err(LxError::EINVAL);
    }
    if matches!(spec, Spec::Descriptor(_)) && !c.sys_admin {
        return Err(LxError::EACCES);
    }
    let flags = keys.remove(spec, c.fsuid, all, evict)?;
    UserOutPtr::<u32>::from(arg + SPEC_SIZE).write(flags)?;
    Ok(0)
}

/// `struct fscrypt_get_key_status_arg`: the specifier and 6 reserved
/// words in; status, flags, user count and 13 reserved words out.
fn key_status(keys: &FsKeys, arg: usize, c: &Caller) -> LxResult<usize> {
    let a = UserInPtr::<u8>::from(arg).read_array(SPEC_SIZE + 24)?;
    let spec = Spec::parse(&a[..SPEC_SIZE])?;
    if a[SPEC_SIZE..].iter().any(|&b| b != 0) {
        return Err(LxError::EINVAL);
    }
    let (status, flags, users) = keys.status(&spec, c.fsuid);
    let mut out = [0u8; 64];
    out[..4].copy_from_slice(&status.to_le_bytes());
    out[4..8].copy_from_slice(&flags.to_le_bytes());
    out[8..12].copy_from_slice(&users.to_le_bytes());
    UserOutPtr::<u8>::from(arg + SPEC_SIZE + 24).write_array(&out)?;
    Ok(0)
}

/// `fscrypt_get_key` of a v1 policy: the `logon` key `fscrypt:<desc>`
/// (or the filesystem's own prefix, `ext4:<desc>`) in the keyrings of the
/// thread asking. Its payload is `struct fscrypt_key`: mode, 64 raw
/// bytes, size.
pub fn keyring_v1_key(desc: &[u8; 8], fs_prefix: &str) -> Option<Vec<u8>> {
    let caller = current_key_caller()?;
    let h = hex(desc);
    for prefix in ["fscrypt", fs_prefix] {
        let Ok(key) = caller.search_process("logon", &alloc::format!("{}:{}", prefix, h)) else {
            continue;
        };
        let got = key.with_payload(|p| match p {
            Payload::Bytes(b) if b.len() == 72 => {
                let size = u32::from_le_bytes(b[68..72].try_into().unwrap()) as usize;
                (1..=64).contains(&size).then(|| b[4..4 + size].to_vec())
            }
            _ => None,
        });
        if got.is_some() {
            return got;
        }
    }
    None
}

/// The key service's view of the thread making the current call.
pub fn current_key_caller() -> Option<keys::Caller> {
    use crate::process::ProcessExt;
    use crate::thread::ThreadExt;
    let arc = kernel_hal::thread::get_current_thread()?;
    let thread = arc.downcast::<zircon_object::task::Thread>().ok()?;
    let proc = thread.proc();
    let lp = proc.try_linux()?;
    let creds = lp.credentials();
    let tk = thread.lock_linux().keys.clone();
    Some(keys::Caller { creds, keys: tk })
}
