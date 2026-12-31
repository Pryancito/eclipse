//! The kernel key retention service (`security/keys`): keys, keyrings, who
//! may do what to them, and what each user may hold.
//!
//! A key has a serial, a type ([`KeyType`]: `user`, `logon`, `big_key`,
//! `keyring`, `encrypted`, `dns_resolver`), a description, an owner and a
//! permission word, and a payload the type gives it. A keyring is a key
//! whose payload is links to other keys. A key lives for as long as
//! something holds it -- a keyring's link, a thread's keyring slot -- and
//! is gone the moment the last of them lets go (Linux's `key_put` and its
//! garbage collector, which unlinks dead keys and frees the unreferenced):
//! its serial no longer names anything (`ENOKEY`) and its user's quota gets
//! it back. A revoked or expired key stays linked for `gc_delay` seconds,
//! answering `EKEYREVOKED` or `EKEYEXPIRED`; an invalidated one is gone at
//! once.
//!
//! The permission word is Linux's: four bytes, possessor, user, group and
//! other, of view, read, write, search, link and setattr. A key is
//! possessed by a thread when it can be reached from the thread's own
//! thread, process or session keyring through keyrings it may search; its
//! possessor bits add to the ones its user, group or other byte gives
//! (`key_task_permission`).
//!
//! What a thread holds ([`ThreadKeys`]) is part of its credentials: its
//! session keyring (kept across `fork` and `execve`), its thread keyring
//! (dropped by both), its process keyring (shared by the threads of a
//! process, dropped by `fork` and `execve`) and where `request_key` puts
//! what it makes.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicI32, Ordering};
use lock::Mutex;

use super::Credentials;
use crate::error::{LxError, LxResult};

pub mod asymmetric;
pub mod dh;
mod encrypted;
pub mod proc;
#[cfg(test)]
mod tests;
pub mod types;
pub use asymmetric::fs_verity_keyring;

/// `KEY_POS_VIEW` ... `KEY_OTH_ALL`.
pub const KEY_POS_VIEW: u32 = 0x0100_0000;
pub const KEY_POS_READ: u32 = 0x0200_0000;
pub const KEY_POS_WRITE: u32 = 0x0400_0000;
pub const KEY_POS_SEARCH: u32 = 0x0800_0000;
pub const KEY_POS_LINK: u32 = 0x1000_0000;
pub const KEY_POS_SETATTR: u32 = 0x2000_0000;
pub const KEY_POS_ALL: u32 = 0x3f00_0000;
pub const KEY_USR_VIEW: u32 = 0x0001_0000;
pub const KEY_USR_READ: u32 = 0x0002_0000;
pub const KEY_USR_WRITE: u32 = 0x0004_0000;
pub const KEY_USR_SEARCH: u32 = 0x0008_0000;
pub const KEY_USR_LINK: u32 = 0x0010_0000;
pub const KEY_USR_ALL: u32 = 0x003f_0000;
pub const KEY_GRP_ALL: u32 = 0x0000_3f00;
pub const KEY_OTH_ALL: u32 = 0x0000_003f;

/// The special ids (`KEY_SPEC_*`).
pub const KEY_SPEC_THREAD_KEYRING: i32 = -1;
pub const KEY_SPEC_PROCESS_KEYRING: i32 = -2;
pub const KEY_SPEC_SESSION_KEYRING: i32 = -3;
pub const KEY_SPEC_USER_KEYRING: i32 = -4;
pub const KEY_SPEC_USER_SESSION_KEYRING: i32 = -5;
pub const KEY_SPEC_GROUP_KEYRING: i32 = -6;
pub const KEY_SPEC_REQKEY_AUTH_KEY: i32 = -7;
pub const KEY_SPEC_REQUESTOR_KEYRING: i32 = -8;

/// Where `request_key` links what it makes (`KEY_REQKEY_DEFL_*`).
pub const KEY_REQKEY_DEFL_NO_CHANGE: i32 = -1;
pub const KEY_REQKEY_DEFL_DEFAULT: i32 = 0;
pub const KEY_REQKEY_DEFL_THREAD_KEYRING: i32 = 1;
pub const KEY_REQKEY_DEFL_PROCESS_KEYRING: i32 = 2;
pub const KEY_REQKEY_DEFL_SESSION_KEYRING: i32 = 3;
pub const KEY_REQKEY_DEFL_USER_KEYRING: i32 = 4;
pub const KEY_REQKEY_DEFL_USER_SESSION_KEYRING: i32 = 5;
pub const KEY_REQKEY_DEFL_GROUP_KEYRING: i32 = 6;
pub const KEY_REQKEY_DEFL_REQUESTOR_KEYRING: i32 = 7;

/// `KEY_MAX_DESC_SIZE`: the longest description, NUL included.
pub const KEY_MAX_DESC_SIZE: usize = 4096;
/// `KEYRING_SEARCH_MAX_DEPTH`: how deep a search or a link nests.
const MAX_DEPTH: usize = 6;
/// How long a negative key made by `request_key` stays
/// (`key_negative_timeout`, seconds).
const NEGATIVE_TIMEOUT: u64 = 60;

/// What an operation needs of a key (`KEY_NEED_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyNeed {
    View = 0x01,
    Read = 0x02,
    Write = 0x04,
    Search = 0x08,
    Link = 0x10,
    SetAttr = 0x20,
}

/// What a key's type keeps for it.
pub enum Payload {
    /// Nothing: a revoked or negative key.
    None,
    /// Bytes: `user`, `logon`, `big_key`, `dns_resolver`.
    Bytes(Vec<u8>),
    /// A keyring's links, oldest first. Two links never share a type and a
    /// description: a new one takes the place of the old.
    Ring(Vec<Arc<Key>>),
    /// What a type keeps in a shape of its own (`encrypted`, `asymmetric`).
    Other(Arc<dyn Any + Send + Sync>),
}

impl Payload {
    /// A copy to work on outside the key's lock: links and shared payloads
    /// are counted references, only bytes are copied.
    fn snapshot(&self) -> Payload {
        match self {
            Payload::None => Payload::None,
            Payload::Bytes(b) => Payload::Bytes(b.clone()),
            Payload::Ring(l) => Payload::Ring(l.clone()),
            Payload::Other(o) => Payload::Other(o.clone()),
        }
    }
}

/// What a type makes of the payload `add_key` or `KEYCTL_UPDATE` was given
/// (`struct key_preparsed_payload`).
pub struct Prepared {
    pub payload: Payload,
    /// The bytes it charges to its owner's quota, besides its description.
    pub quotalen: usize,
    /// The description it names itself by when the caller gave none.
    pub description: Option<String>,
    /// Seconds from now until it expires, if it does.
    pub expiry: Option<u64>,
}

impl Prepared {
    pub fn bytes(data: &[u8]) -> Self {
        Prepared {
            payload: Payload::Bytes(data.to_vec()),
            quotalen: data.len(),
            description: None,
            expiry: None,
        }
    }
}

/// A keyring's restriction (`struct key_restriction`): what may be linked
/// into it.
#[derive(Clone)]
#[allow(clippy::type_complexity)]
pub enum Restriction {
    /// Nothing (`restrict_link_reject`).
    RejectAll,
    /// A type's own check, by name: `check` answers for each key linked.
    Type {
        type_name: &'static str,
        check: Arc<dyn Fn(&Key) -> LxResult<()> + Send + Sync>,
        /// The keyring the check trusts, for the cycle test.
        keyring: Option<Arc<Key>>,
    },
}

/// A key type (`struct key_type`).
pub trait KeyType: Send + Sync {
    fn name(&self) -> &'static str;
    /// `vet_description`.
    fn vet_description(&self, _desc: &str) -> LxResult<()> {
        Ok(())
    }
    /// `preparse` + `instantiate`: what `data` makes. `caller` is who adds
    /// it, for a type that looks other keys up.
    fn preparse(&self, data: &[u8], caller: &Caller) -> LxResult<Prepared>;
    /// Whether the type has `update`.
    fn can_update(&self) -> bool {
        false
    }
    /// `update`: the payload `data` makes of `key` (whose payload is `old`).
    fn update(&self, _old: &Payload, _data: &[u8], _caller: &Caller) -> LxResult<Prepared> {
        Err(LxError::EOPNOTSUPP)
    }
    /// Whether the type has `read`.
    fn can_read(&self) -> bool {
        false
    }
    /// `read`: what `KEYCTL_READ` gives. `buflen` is how much the caller
    /// has room for, for a type that does work only when it fits.
    fn read(&self, _payload: &Payload, _buflen: usize, _caller: &Caller) -> LxResult<Vec<u8>> {
        Err(LxError::EOPNOTSUPP)
    }
    /// `describe`: what `/proc/keys` shows after the description.
    fn describe(&self, payload: &Payload) -> String {
        match payload {
            Payload::Bytes(b) => alloc::format!(": {}", b.len()),
            _ => String::new(),
        }
    }
    /// `lookup_restriction`: the restriction `KEYCTL_RESTRICT_KEYRING`
    /// names with this type.
    fn lookup_restriction(&self, _restriction: Option<&str>) -> LxResult<Restriction> {
        Err(LxError::ENOENT)
    }
}

/// The types `add_key` knows, by name; another part of the kernel adds its
/// own with [`register_type`].
static TYPES: Mutex<Vec<&'static dyn KeyType>> = Mutex::new(Vec::new());

/// `register_key_type`.
pub fn register_type(t: &'static dyn KeyType) {
    let mut types = registry();
    if !types.iter().any(|k| k.name() == t.name()) {
        types.push(t);
    }
}

/// The registry, with the built-in types in it.
fn registry() -> lock::MutexGuard<'static, Vec<&'static dyn KeyType>> {
    let mut types = TYPES.lock();
    if types.is_empty() {
        types.extend(types::builtin());
    }
    types
}

/// `key_type_lookup`: `ENOKEY` for a type nobody registered.
pub fn type_lookup(name: &str) -> LxResult<&'static dyn KeyType> {
    registry()
        .iter()
        .copied()
        .find(|t| t.name() == name)
        .ok_or(LxError::ENOKEY)
}

const F_REVOKED: u32 = 1 << 0;
const F_INVALIDATED: u32 = 1 << 1;
const F_NEGATIVE: u32 = 1 << 2;
const F_IN_QUOTA: u32 = 1 << 3;

struct KeyState {
    uid: u32,
    gid: u32,
    perm: u32,
    flags: u32,
    /// The error a negative key answers (`ENOKEY` unless rejected).
    reject: LxError,
    /// Monotonic seconds at which it expires.
    expiry: Option<u64>,
    /// Monotonic seconds at which it was revoked.
    revoked_at: Option<u64>,
    payload: Payload,
    /// Bytes charged to the owner: description + 1 + the type's own.
    quotalen: usize,
    /// The user the key is charged to.
    owner: Arc<KeyUser>,
    restriction: Option<Restriction>,
}

/// A key (`struct key`).
pub struct Key {
    serial: i32,
    ktype: &'static dyn KeyType,
    description: String,
    state: Mutex<KeyState>,
}

impl core::fmt::Debug for Key {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "Key({} {} {:?})",
            self.serial,
            self.ktype.name(),
            self.description
        )
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        let st = self.state.get_mut();
        if st.flags & F_IN_QUOTA != 0 {
            st.owner.uncharge(st.quotalen);
        }
        st.owner.nkeys.fetch_sub(1, Ordering::Relaxed);
        if st.flags & F_NEGATIVE == 0 {
            st.owner.nikeys.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// Monotonic seconds.
fn now_secs() -> u64 {
    kernel_hal::timer::timer_now().as_secs()
}

impl Key {
    pub fn serial(&self) -> i32 {
        self.serial
    }

    pub fn type_name(&self) -> &'static str {
        self.ktype.name()
    }

    pub fn description(&self) -> &str {
        &self.description
    }

    pub fn is_keyring(&self) -> bool {
        self.ktype.name() == "keyring"
    }

    pub fn perm(&self) -> u32 {
        self.state.lock().perm
    }

    pub fn uid(&self) -> u32 {
        self.state.lock().uid
    }

    pub fn gid(&self) -> u32 {
        self.state.lock().gid
    }

    /// `key_validate`: `EKEYREVOKED`, `EKEYEXPIRED`, or `ENOKEY` for an
    /// invalidated key.
    pub fn validate(&self) -> LxResult<()> {
        let st = self.state.lock();
        Self::validate_state(&st)
    }

    fn validate_state(st: &KeyState) -> LxResult<()> {
        if st.flags & F_INVALIDATED != 0 {
            return Err(LxError::ENOKEY);
        }
        if st.flags & F_REVOKED != 0 {
            return Err(LxError::EKEYREVOKED);
        }
        if st.expiry.is_some_and(|e| e <= now_secs()) {
            return Err(LxError::EKEYEXPIRED);
        }
        Ok(())
    }

    /// `key_read_state`: the error of a negative key.
    pub fn negative(&self) -> Option<LxError> {
        let st = self.state.lock();
        (st.flags & F_NEGATIVE != 0).then_some(st.reject)
    }

    fn invalidated(&self) -> bool {
        self.state.lock().flags & F_INVALIDATED != 0
    }

    /// Whether the collector would have taken it: invalidated, or revoked
    /// or expired for longer than `gc_delay`.
    fn collectable(&self, now: u64) -> bool {
        let st = self.state.lock();
        if st.flags & F_INVALIDATED != 0 {
            return true;
        }
        let delay = gc_delay();
        let dead_since = match (st.revoked_at, st.expiry) {
            (Some(r), Some(e)) => Some(r.min(e)),
            (Some(r), None) => Some(r),
            (None, Some(e)) if e <= now => Some(e),
            _ => None,
        };
        dead_since.is_some_and(|d| now >= d + delay)
    }

    /// `KEYCTL_DESCRIBE`'s text, without its final NUL:
    /// `<type>;<uid>;<gid>;<perm>;<description>`.
    pub fn describe(&self) -> String {
        let st = self.state.lock();
        alloc::format!(
            "{};{};{};{:08x};{}",
            self.ktype.name(),
            st.uid,
            st.gid,
            st.perm,
            self.description
        )
    }

    /// `key_task_permission`: whether `creds` may do `need` to this key,
    /// `possessed` or not.
    pub fn permits(&self, creds: &Credentials, possessed: bool, need: KeyNeed) -> bool {
        let st = self.state.lock();
        let perm = st.perm;
        let mut kperm = if st.uid == creds.fsuid {
            perm >> 16
        } else if perm & KEY_GRP_ALL != 0
            && (st.gid == creds.fsgid || creds.groups.contains(&st.gid))
        {
            perm >> 8
        } else {
            perm
        };
        if possessed {
            kperm |= perm >> 24;
        }
        kperm & need as u32 != 0
    }

    /// `KEYCTL_SETPERM`: only the owner (or `CAP_SYS_ADMIN`) sets the word,
    /// and only to bits that mean something (`EINVAL`); the caller has
    /// already been allowed `SetAttr`.
    pub fn set_perm(&self, creds: &Credentials, perm: u32) -> LxResult<()> {
        if perm & !(KEY_POS_ALL | KEY_USR_ALL | KEY_GRP_ALL | KEY_OTH_ALL) != 0 {
            return Err(LxError::EINVAL);
        }
        let mut st = self.state.lock();
        if st.uid != creds.fsuid && !creds.capable(super::CAP_SYS_ADMIN) {
            return Err(LxError::EACCES);
        }
        st.perm = perm;
        Ok(())
    }

    /// `KEYCTL_CHOWN`: the owner may set the group to one of its own; only
    /// `CAP_SYS_ADMIN` gives a key away, and the new owner's quota takes it
    /// (`EDQUOT`).
    pub fn chown(&self, creds: &Credentials, uid: Option<u32>, gid: Option<u32>) -> LxResult<()> {
        let admin = creds.capable(super::CAP_SYS_ADMIN);
        let mut st = self.state.lock();
        if !admin {
            if uid.is_some_and(|u| u != st.uid) {
                return Err(LxError::EACCES);
            }
            if let Some(g) = gid {
                if g != st.gid && g != creds.fsgid && !creds.groups.contains(&g) {
                    return Err(LxError::EACCES);
                }
            }
        }
        if let Some(u) = uid.filter(|&u| u != st.uid) {
            let new = key_user(u);
            if st.flags & F_IN_QUOTA != 0 {
                new.charge(st.quotalen, false)?;
                st.owner.uncharge(st.quotalen);
            }
            new.nkeys.fetch_add(1, Ordering::Relaxed);
            st.owner.nkeys.fetch_sub(1, Ordering::Relaxed);
            if st.flags & F_NEGATIVE == 0 {
                new.nikeys.fetch_add(1, Ordering::Relaxed);
                st.owner.nikeys.fetch_sub(1, Ordering::Relaxed);
            }
            st.owner = new;
            st.uid = u;
        }
        if let Some(g) = gid {
            st.gid = g;
        }
        Ok(())
    }

    /// `KEYCTL_SET_TIMEOUT`: expire `secs` from now, or never for 0.
    pub fn set_timeout(&self, secs: u64) {
        self.state.lock().expiry = (secs != 0).then(|| now_secs().saturating_add(secs));
    }

    /// `key_revoke`: the payload goes (a keyring keeps its links until it is
    /// collected, unsearchable), and so does what it charged beyond its
    /// description; the key stays until collected.
    pub fn revoke(&self) {
        let mut st = self.state.lock();
        if st.flags & F_REVOKED != 0 {
            return;
        }
        st.flags |= F_REVOKED;
        st.revoked_at = Some(now_secs());
        if self.is_keyring() {
            return;
        }
        let old = core::mem::replace(&mut st.payload, Payload::None);
        let bare = self.description.len() + 1;
        if st.flags & F_IN_QUOTA != 0 {
            st.owner.uncharge_bytes(st.quotalen.saturating_sub(bare));
        }
        st.quotalen = bare;
        drop(st);
        drop(old);
    }

    /// `key_invalidate`: gone for every lookup at once.
    pub fn invalidate(&self) {
        self.state.lock().flags |= F_INVALIDATED;
    }

    /// The payload, for a type that reads it; `None` once revoked.
    pub fn with_payload<R>(&self, f: impl FnOnce(&Payload) -> R) -> R {
        f(&self.state.lock().payload)
    }

    /// `KEYCTL_UPDATE` / an `add_key` that finds this key: the type makes a
    /// new payload; the quota follows its size.
    pub fn update(&self, data: &[u8], caller: &Caller) -> LxResult<()> {
        if !self.ktype.can_update() {
            return Err(LxError::EOPNOTSUPP);
        }
        let old = {
            let st = self.state.lock();
            if st.flags & F_NEGATIVE != 0 {
                return Err(LxError::ENOKEY);
            }
            Self::validate_state(&st)?;
            st.payload.snapshot()
        };
        let prep = self.ktype.update(&old, data, caller)?;
        drop(old);
        let mut st = self.state.lock();
        let new_len = self.description.len() + 1 + prep.quotalen;
        if st.flags & F_IN_QUOTA != 0 && new_len > st.quotalen {
            st.owner.charge_bytes(new_len - st.quotalen)?;
        } else if st.flags & F_IN_QUOTA != 0 {
            st.owner.uncharge_bytes(st.quotalen - new_len);
        }
        st.quotalen = new_len;
        if let Some(e) = prep.expiry {
            st.expiry = Some(now_secs() + e);
        }
        let old = core::mem::replace(&mut st.payload, prep.payload);
        drop(st);
        drop(old);
        Ok(())
    }

    /// `KEYCTL_READ`: what the type gives (`EOPNOTSUPP` if it reads
    /// nothing); a keyring reads as the serials it links.
    pub fn read(&self, buflen: usize, caller: &Caller) -> LxResult<Vec<u8>> {
        if self.is_keyring() {
            self.validate()?;
            let keys = self.links();
            let mut out = Vec::with_capacity(keys.len() * 4);
            for k in keys {
                out.extend_from_slice(&k.serial().to_ne_bytes());
            }
            return Ok(out);
        }
        if !self.ktype.can_read() {
            return Err(LxError::EOPNOTSUPP);
        }
        // The type reads a copy: a read may look other keys up (an
        // `encrypted` key's master), and this key may be on the way.
        let payload = {
            let st = self.state.lock();
            Self::validate_state(&st)?;
            st.payload.snapshot()
        };
        self.ktype.read(&payload, buflen, caller)
    }

    /// What `/proc/keys` shows after the type: the description and what
    /// the type says of its payload.
    fn proc_describe(&self) -> String {
        let st = self.state.lock();
        let mut s = self.description.clone();
        if st.flags & F_NEGATIVE == 0 {
            match &st.payload {
                Payload::Ring(l) => {
                    if l.is_empty() {
                        s.push_str(": empty");
                    } else {
                        s.push_str(&alloc::format!(": {}", l.len()));
                    }
                }
                p => s.push_str(&self.ktype.describe(p)),
            }
        }
        s
    }

    // --- keyrings ---------------------------------------------------------

    /// The keys this keyring links, once the collector has had its say;
    /// empty for a key that is not a keyring.
    pub fn links(&self) -> Vec<Arc<Key>> {
        let now = now_secs();
        let (keep, gone) = {
            let mut st = self.state.lock();
            let Payload::Ring(l) = &mut st.payload else {
                return Vec::new();
            };
            let (gone, keep): (Vec<_>, Vec<_>) = core::mem::take(l)
                .into_iter()
                .partition(|k| k.collectable(now));
            *l = keep.clone();
            (keep, gone)
        };
        drop(gone);
        keep
    }

    /// Alias of [`Self::links`] kept for callers that ask for the keys of
    /// a keyring as an option.
    pub fn keys(&self) -> Option<Vec<Arc<Key>>> {
        self.is_keyring().then(|| self.links())
    }

    fn check_keyring(&self) -> LxResult<()> {
        if self.is_keyring() {
            Ok(())
        } else {
            Err(LxError::ENOTDIR)
        }
    }

    /// Whether `key` may go into this keyring: its restriction, and no
    /// cycle (`EDEADLK`) or nesting deeper than a search goes (`ELOOP`).
    fn check_link(&self, key: &Arc<Key>) -> LxResult<()> {
        let restriction = self.state.lock().restriction.clone();
        match restriction {
            Some(Restriction::RejectAll) => return Err(LxError::EPERM),
            Some(Restriction::Type { check, .. }) => check(key)?,
            None => {}
        }
        if key.is_keyring() {
            if core::ptr::eq(&**key, self) {
                return Err(LxError::EDEADLK);
            }
            // Would `self` be found under `key`?
            if reaches(key, self, 1)? {
                return Err(LxError::EDEADLK);
            }
        }
        Ok(())
    }

    /// `__key_link`: put `key` in, in place of a key of the same type and
    /// description.
    fn link_unchecked(&self, key: Arc<Key>) {
        let old = {
            let mut st = self.state.lock();
            let Payload::Ring(l) = &mut st.payload else {
                return;
            };
            let at = l.iter().position(|k| {
                k.ktype.name() == key.ktype.name() && k.description == key.description
            });
            match at {
                Some(i) => Some(core::mem::replace(&mut l[i], key)),
                None => {
                    l.push(key);
                    None
                }
            }
        };
        drop(old);
    }

    /// `key_link`.
    pub fn link(&self, key: Arc<Key>) -> LxResult<()> {
        self.check_keyring()?;
        self.validate()?;
        self.check_link(&key)?;
        self.link_unchecked(key);
        Ok(())
    }

    /// The key of `type_name` and `desc` linked here, if any.
    fn find_link(&self, type_name: &str, desc: &str) -> Option<Arc<Key>> {
        self.links()
            .into_iter()
            .find(|k| k.ktype.name() == type_name && k.description == desc)
    }

    /// `key_unlink`: `ENOENT` if it is not linked here.
    pub fn unlink(&self, key: &Key) -> LxResult<()> {
        self.check_keyring()?;
        let gone = {
            let mut st = self.state.lock();
            let Payload::Ring(l) = &mut st.payload else {
                return Err(LxError::ENOTDIR);
            };
            let i = l
                .iter()
                .position(|k| core::ptr::eq(&**k, key))
                .ok_or(LxError::ENOENT)?;
            l.remove(i)
        };
        drop(gone);
        Ok(())
    }

    /// `keyring_clear`.
    pub fn clear(&self) -> LxResult<()> {
        self.check_keyring()?;
        let gone = {
            let mut st = self.state.lock();
            match &mut st.payload {
                Payload::Ring(l) => core::mem::take(l),
                _ => Vec::new(),
            }
        };
        drop(gone);
        Ok(())
    }

    /// `key_move`: from `from` to `to`, displacing a key of the same type
    /// and description there unless `excl` (`EEXIST`).
    pub fn move_to(self: &Arc<Self>, from: &Key, to: &Key, excl: bool) -> LxResult<()> {
        if core::ptr::eq(from, to) {
            return Ok(());
        }
        from.check_keyring()?;
        to.check_keyring()?;
        if !from.links().iter().any(|k| Arc::ptr_eq(k, self)) {
            return Err(LxError::ENOENT);
        }
        if excl && to.find_link(self.type_name(), &self.description).is_some() {
            return Err(LxError::EEXIST);
        }
        to.check_link(self)?;
        from.unlink(self)?;
        to.link_unchecked(self.clone());
        Ok(())
    }

    /// `KEYCTL_RESTRICT_KEYRING`.
    pub fn restrict(&self, restriction: Restriction) -> LxResult<()> {
        self.check_keyring()?;
        if let Restriction::Type {
            keyring: Some(ref k),
            ..
        } = restriction
        {
            if core::ptr::eq(&**k, self) || reaches_restriction(k, self, 0) {
                return Err(LxError::EDEADLK);
            }
        }
        let mut st = self.state.lock();
        if st.restriction.is_some() {
            return Err(LxError::EEXIST);
        }
        st.restriction = Some(restriction);
        Ok(())
    }
}

/// Whether `target` is linked under `ring`, at most `MAX_DEPTH` keyrings
/// down: `ELOOP` past that.
fn reaches(ring: &Arc<Key>, target: &Key, depth: usize) -> LxResult<bool> {
    if depth > MAX_DEPTH {
        return Err(LxError::ELOOP);
    }
    for k in ring.links() {
        if core::ptr::eq(&*k, target) {
            return Ok(true);
        }
        if k.is_keyring() && reaches(&k, target, depth + 1)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the chain of trusted keyrings that `ring`'s restriction names
/// comes back to `target` (`keyring_detect_restriction_cycle`).
fn reaches_restriction(ring: &Arc<Key>, target: &Key, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return true;
    }
    let next = match &ring.state.lock().restriction {
        Some(Restriction::Type {
            keyring: Some(k), ..
        }) => k.clone(),
        _ => return false,
    };
    core::ptr::eq(&*next, target) || reaches_restriction(&next, target, depth + 1)
}

// --- users and their quotas ----------------------------------------------

/// What one user holds (`struct key_user`).
pub struct KeyUser {
    uid: u32,
    /// Keys owned, and the instantiated ones among them.
    nkeys: AtomicI32,
    nikeys: AtomicI32,
    quota: Mutex<(usize, usize)>,
}

impl KeyUser {
    /// The ceilings of this user (`key_quota_*maxkeys`, `*maxbytes`).
    pub fn limits(&self) -> (usize, usize) {
        quota_limits(self.uid)
    }

    /// Charge one key of `bytes`: `EDQUOT` past the user's ceilings unless
    /// `overrun` (the keyrings the kernel makes on a thread's behalf).
    fn charge(&self, bytes: usize, overrun: bool) -> LxResult<()> {
        let (maxkeys, maxbytes) = self.limits();
        let mut q = self.quota.lock();
        if !overrun && (q.0 + 1 > maxkeys || q.1.checked_add(bytes).is_none_or(|t| t > maxbytes)) {
            return Err(LxError::EDQUOT);
        }
        q.0 += 1;
        q.1 += bytes;
        Ok(())
    }

    fn charge_bytes(&self, bytes: usize) -> LxResult<()> {
        let (_, maxbytes) = self.limits();
        let mut q = self.quota.lock();
        if q.1 + bytes > maxbytes {
            return Err(LxError::EDQUOT);
        }
        q.1 += bytes;
        Ok(())
    }

    fn uncharge_bytes(&self, bytes: usize) {
        let mut q = self.quota.lock();
        q.1 = q.1.saturating_sub(bytes);
    }

    fn uncharge(&self, bytes: usize) {
        let mut q = self.quota.lock();
        q.0 = q.0.saturating_sub(1);
        q.1 = q.1.saturating_sub(bytes);
    }
}

static USERS: Mutex<BTreeMap<u32, Arc<KeyUser>>> = Mutex::new(BTreeMap::new());

/// `key_user_lookup`.
fn key_user(uid: u32) -> Arc<KeyUser> {
    USERS
        .lock()
        .entry(uid)
        .or_insert_with(|| {
            Arc::new(KeyUser {
                uid,
                nkeys: AtomicI32::new(0),
                nikeys: AtomicI32::new(0),
                quota: Mutex::new((0, 0)),
            })
        })
        .clone()
}

/// The users with keys, for `/proc/key-users`: uid, usage, keys,
/// instantiated keys, quota keys and bytes.
pub(crate) fn key_users() -> Vec<(u32, usize, i32, i32, usize, usize)> {
    let users: Vec<_> = USERS.lock().values().cloned().collect();
    users
        .into_iter()
        .filter(|u| u.nkeys.load(Ordering::Relaxed) > 0)
        .map(|u| {
            let q = *u.quota.lock();
            (
                u.uid,
                Arc::strong_count(&u) - 1,
                u.nkeys.load(Ordering::Relaxed),
                u.nikeys.load(Ordering::Relaxed),
                q.0,
                q.1,
            )
        })
        .collect()
}

/// Bytes charged to a user's key quota for something that is not a key
/// of the store but counts as one, as an fscrypt master key's user claim
/// does (`key_type_fscrypt_user`): given back when dropped.
pub struct QuotaCharge {
    owner: Arc<KeyUser>,
    bytes: usize,
}

impl Drop for QuotaCharge {
    fn drop(&mut self) {
        self.owner.uncharge(self.bytes);
        self.owner.nkeys.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Charge `uid` one key of `bytes`: `EDQUOT` past its quota.
pub fn charge_quota(uid: u32, bytes: usize) -> LxResult<QuotaCharge> {
    let owner = key_user(uid);
    owner.charge(bytes, false)?;
    owner.nkeys.fetch_add(1, Ordering::Relaxed);
    Ok(QuotaCharge { owner, bytes })
}

/// `/proc/sys/kernel/keys`: the ceilings of `uid` (root's own for uid 0)
/// and the collector's delay, as written there.
pub fn quota_limits(uid: u32) -> (usize, usize) {
    crate::sysctl::keys_quota(uid)
}

/// `key_gc_delay`, seconds.
pub fn gc_delay() -> u64 {
    crate::sysctl::keys_gc_delay_secs()
}

/// `persistent_keyring_expiry`, seconds.
pub fn persistent_keyring_expiry() -> u64 {
    crate::sysctl::keys_persistent_keyring_expiry_secs()
}

// --- making keys -----------------------------------------------------------

/// Every key alive, by serial.
static KEYS: Mutex<BTreeMap<i32, Weak<Key>>> = Mutex::new(BTreeMap::new());

/// A serial nobody has: Linux gives random positive ones, so a program can
/// count on no order.
fn new_serial() -> i32 {
    static LAST: AtomicI32 = AtomicI32::new(0);
    loop {
        let mut b = [0u8; 4];
        kernel_hal::rand::fill_random(&mut b);
        let mut s = (u32::from_ne_bytes(b) >> 1) as i32;
        if s < 3 {
            s = LAST
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_add(0x1000_0000)
                & 0x7fff_ffff;
        }
        let mut keys = KEYS.lock();
        let taken = keys.get(&s).is_some_and(|w| w.strong_count() > 0);
        if !taken && s != i32::MAX {
            keys.remove(&s);
            return s;
        }
    }
}

/// How a key is charged (`KEY_ALLOC_*`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Charge {
    /// To its owner, within the quota (`KEY_ALLOC_IN_QUOTA`).
    InQuota,
    /// To its owner, past the quota if need be (`KEY_ALLOC_QUOTA_OVERRUN`).
    Overrun,
    /// Not at all (`KEY_ALLOC_NOT_IN_QUOTA`): the kernel's own keyrings.
    NotInQuota,
}

/// `key_alloc` + instantiate: a key owned by `uid`/`gid`.
#[allow(clippy::too_many_arguments)]
fn alloc_key(
    ktype: &'static dyn KeyType,
    description: &str,
    uid: u32,
    gid: u32,
    perm: u32,
    charge: Charge,
    payload: Payload,
    datalen: usize,
    negative: bool,
) -> LxResult<Arc<Key>> {
    let owner = key_user(uid);
    let quotalen = description.len() + 1 + datalen;
    if charge != Charge::NotInQuota {
        owner.charge(quotalen, charge == Charge::Overrun)?;
    }
    owner.nkeys.fetch_add(1, Ordering::Relaxed);
    if !negative {
        owner.nikeys.fetch_add(1, Ordering::Relaxed);
    }
    let key = Arc::new(Key {
        serial: new_serial(),
        ktype,
        description: String::from(description),
        state: Mutex::new(KeyState {
            uid,
            gid,
            perm,
            flags: if charge != Charge::NotInQuota {
                F_IN_QUOTA
            } else {
                0
            } | if negative { F_NEGATIVE } else { 0 },
            reject: LxError::ENOKEY,
            expiry: None,
            revoked_at: None,
            payload,
            quotalen,
            owner,
            restriction: None,
        }),
    });
    let mut keys = KEYS.lock();
    if keys.len() > 64 {
        keys.retain(|_, k| k.strong_count() > 0);
    }
    keys.insert(key.serial, Arc::downgrade(&key));
    Ok(key)
}

/// A new keyring owned by `uid`/`gid`.
pub fn new_keyring(
    description: &str,
    uid: u32,
    gid: u32,
    perm: u32,
    charge: Charge,
) -> LxResult<Arc<Key>> {
    alloc_key(
        &types::KEYRING,
        description,
        uid,
        gid,
        perm,
        charge,
        Payload::Ring(Vec::new()),
        0,
        false,
    )
}

/// The key `serial`, if it is alive and not invalidated (`key_lookup`).
pub fn find_key(serial: i32) -> Option<Arc<Key>> {
    let weak = KEYS.lock().get(&serial).cloned()?;
    weak.upgrade().filter(|k| !k.invalidated())
}

/// Every key alive, by serial.
pub fn all_keys() -> Vec<Arc<Key>> {
    // The kernel's own keyrings are there from boot on Linux.
    fs_verity_keyring();
    let weaks: Vec<_> = KEYS.lock().values().cloned().collect();
    weaks
        .iter()
        .filter_map(Weak::upgrade)
        .filter(|k| !k.invalidated())
        .collect()
}

static USER_SESSION: Mutex<BTreeMap<u32, Arc<Key>>> = Mutex::new(BTreeMap::new());
static USER_KEYRING: Mutex<BTreeMap<u32, Arc<Key>>> = Mutex::new(BTreeMap::new());

/// The user keyring of `creds`' real user (`_uid.<uid>`): made on first
/// use, and kept for as long as the kernel runs. A keyring somebody else
/// made with that name is not it.
pub fn user_keyring(creds: &Credentials) -> Arc<Key> {
    per_user(&USER_KEYRING, "_uid", creds, true)
}

/// The user session keyring (`_uid_ses.<uid>`): what a thread that never
/// joined a session keyring has. It links the user keyring.
pub fn user_session_keyring(creds: &Credentials) -> Arc<Key> {
    per_user(&USER_SESSION, "_uid_ses", creds, true)
}

fn existing_user_session(creds: &Credentials) -> Option<Arc<Key>> {
    USER_SESSION.lock().get(&creds.ruid).cloned()
}

fn per_user(
    map: &Mutex<BTreeMap<u32, Arc<Key>>>,
    prefix: &str,
    creds: &Credentials,
    _create: bool,
) -> Arc<Key> {
    let uid = creds.ruid;
    if let Some(k) = map.lock().get(&uid) {
        return k.clone();
    }
    let name = alloc::format!("{}.{}", prefix, uid);
    let key = new_keyring(
        &name,
        uid,
        u32::MAX,
        KEY_POS_ALL | KEY_USR_ALL,
        Charge::Overrun,
    )
    .or_else(|_| {
        new_keyring(
            &name,
            uid,
            u32::MAX,
            KEY_POS_ALL | KEY_USR_ALL,
            Charge::NotInQuota,
        )
    })
    .expect("a keyring outside any quota");
    let key = map.lock().entry(uid).or_insert(key).clone();
    if prefix == "_uid_ses" {
        let user = user_keyring(creds);
        let _ = key.link(user);
    }
    key
}

/// A kernel keyring of root's, made once and kept, by name (`.fs-verity`,
/// `.builtin_trusted_keys`...): visible in `/proc/keys`, never joinable.
pub fn system_keyring(name: &'static str, perm: u32) -> Arc<Key> {
    static RINGS: Mutex<BTreeMap<&'static str, Arc<Key>>> = Mutex::new(BTreeMap::new());
    if let Some(k) = RINGS.lock().get(name) {
        return k.clone();
    }
    let key = new_keyring(name, 0, 0, perm, Charge::NotInQuota).expect("not in quota");
    RINGS.lock().entry(name).or_insert(key).clone()
}

/// `join_session_keyring`: the keyring a `KEYCTL_JOIN_SESSION_KEYRING`
/// gives the caller. With no name, a new anonymous one (`_ses`). A name
/// starting with `.` is the kernel's (`EPERM`). With another name, a keyring
/// of that name the caller may search, or else a new one of that name.
pub fn join_session_keyring(creds: &Credentials, name: Option<&str>) -> LxResult<Arc<Key>> {
    let Some(name) = name else {
        return new_keyring(
            "_ses",
            creds.ruid,
            creds.rgid,
            KEY_POS_ALL | KEY_USR_VIEW | KEY_USR_READ,
            Charge::InQuota,
        );
    };
    if name.starts_with('.') {
        return Err(LxError::EPERM);
    }
    if let Some(found) = find_keyring_by_name(creds, name) {
        return Ok(found);
    }
    new_keyring(
        name,
        creds.ruid,
        creds.rgid,
        KEY_POS_ALL | KEY_USR_VIEW | KEY_USR_READ | KEY_USR_LINK,
        Charge::InQuota,
    )
}

/// `find_keyring_by_name`: a live keyring of that name the caller may
/// search, not one of the users' own.
fn find_keyring_by_name(creds: &Credentials, name: &str) -> Option<Arc<Key>> {
    all_keys().into_iter().find(|k| {
        k.is_keyring()
            && k.description == name
            && !name.starts_with("_uid")
            && k.validate().is_ok()
            && k.permits(creds, false, KeyNeed::Search)
    })
}

// --- a thread's keyrings ---------------------------------------------------

/// The keyrings in a thread's credentials (`cred->*_keyring`).
#[derive(Clone, Default)]
pub struct ThreadKeys {
    /// Its session keyring: `None` until it joins or is given one, when its
    /// user's session keyring stands in.
    pub session: Option<Arc<Key>>,
    /// Its thread keyring, made on first use.
    pub thread: Option<Arc<Key>>,
    /// Its process keyring, made on first use and shared by every thread of
    /// the process.
    pub process: Arc<Mutex<Option<Arc<Key>>>>,
    /// `jit_keyring`: where `request_key` links a key it makes.
    pub reqkey_default: i32,
}

impl ThreadKeys {
    /// What a new thread of the same process takes (`copy_creds` with
    /// `CLONE_THREAD`): the session and the process keyring; a thread
    /// keyring of its own.
    pub fn for_new_thread(&self) -> Self {
        ThreadKeys {
            session: self.session.clone(),
            thread: None,
            process: self.process.clone(),
            reqkey_default: self.reqkey_default,
        }
    }

    /// What a forked child takes: only the session keyring.
    pub fn for_fork(&self) -> Self {
        ThreadKeys {
            session: self.session.clone(),
            thread: None,
            process: Arc::new(Mutex::new(None)),
            reqkey_default: self.reqkey_default,
        }
    }

    /// What `execve` leaves (`prepare_exec_creds`): the session keyring.
    pub fn reset_for_exec(&mut self) {
        self.thread = None;
        self.process = Arc::new(Mutex::new(None));
    }

    pub fn process_keyring(&self) -> Option<Arc<Key>> {
        self.process.lock().clone()
    }
}

/// Who is asking: the credentials and the keyrings of the calling thread,
/// which a lookup may add to (a thread or process keyring made on first
/// use, a session keyring installed); the caller writes `keys` back.
pub struct Caller {
    pub creds: Credentials,
    pub keys: ThreadKeys,
}

/// How a lookup treats what it finds (`KEY_LOOKUP_*`).
#[derive(Clone, Copy, Default)]
pub struct Lookup {
    /// Make the thread, process or session keyring if it is missing.
    pub create: bool,
    /// A negative key will do (`KEY_LOOKUP_PARTIAL`), but a revoked or
    /// expired one is refused.
    pub partial: bool,
}

pub const CREATE: Lookup = Lookup {
    create: true,
    partial: false,
};
pub const PLAIN: Lookup = Lookup {
    create: false,
    partial: false,
};
pub const PARTIAL: Lookup = Lookup {
    create: false,
    partial: true,
};
pub const CREATE_PARTIAL: Lookup = Lookup {
    create: true,
    partial: true,
};

impl Caller {
    fn session_or_user(&self) -> Option<Arc<Key>> {
        self.keys
            .session
            .clone()
            .or_else(|| existing_user_session(&self.creds))
    }

    /// The thread, process and session keyrings, the places a search
    /// starts and possession is decided from.
    fn roots(&self) -> Vec<Arc<Key>> {
        let mut v = Vec::new();
        v.extend(self.keys.thread.clone());
        v.extend(self.keys.process_keyring());
        v.extend(self.session_or_user());
        v
    }

    /// `install_thread_keyring`.
    pub fn thread_keyring(&mut self) -> LxResult<Arc<Key>> {
        if let Some(k) = &self.keys.thread {
            return Ok(k.clone());
        }
        let k = new_keyring(
            "_tid",
            self.creds.ruid,
            self.creds.rgid,
            KEY_POS_ALL | KEY_USR_VIEW,
            Charge::Overrun,
        )?;
        self.keys.thread = Some(k.clone());
        Ok(k)
    }

    /// `install_process_keyring`.
    pub fn process_keyring(&mut self) -> LxResult<Arc<Key>> {
        let mut slot = self.keys.process.lock();
        if let Some(k) = &*slot {
            return Ok(k.clone());
        }
        let k = new_keyring(
            "_pid",
            self.creds.ruid,
            self.creds.rgid,
            KEY_POS_ALL | KEY_USR_VIEW,
            Charge::Overrun,
        )?;
        *slot = Some(k.clone());
        Ok(k)
    }

    /// The session keyring: a missing one is the user's session keyring,
    /// installed, or with `create` a new anonymous one.
    fn session_keyring(&mut self, create: bool) -> LxResult<Arc<Key>> {
        if let Some(k) = &self.keys.session {
            return Ok(k.clone());
        }
        let k = if create {
            join_session_keyring(&self.creds, None)?
        } else {
            user_session_keyring(&self.creds)
        };
        self.keys.session = Some(k.clone());
        Ok(k)
    }

    /// `lookup_user_key`: the key `id` names, whether the caller possesses
    /// it, once it may do `need` to it (`EACCES` if not); `ENOKEY` for a
    /// key that is not there, `EINVAL` for a special id that means nothing.
    /// `need` `None` defers the permission check to the caller.
    pub fn lookup(
        &mut self,
        id: i32,
        how: Lookup,
        need: Option<KeyNeed>,
    ) -> LxResult<(Arc<Key>, bool)> {
        let (key, possessed) = match id {
            KEY_SPEC_THREAD_KEYRING => match &self.keys.thread {
                Some(k) => (k.clone(), true),
                None if how.create => (self.thread_keyring()?, true),
                None => return Err(LxError::ENOKEY),
            },
            KEY_SPEC_PROCESS_KEYRING => match self.keys.process_keyring() {
                Some(k) => (k, true),
                None if how.create => (self.process_keyring()?, true),
                None => return Err(LxError::ENOKEY),
            },
            KEY_SPEC_SESSION_KEYRING => (self.session_keyring(how.create)?, true),
            KEY_SPEC_USER_KEYRING => (user_keyring(&self.creds), true),
            KEY_SPEC_USER_SESSION_KEYRING => (user_session_keyring(&self.creds), true),
            // No `request_key` upcall here: nobody holds an authorisation
            // key, so there is none and no requestor to name.
            KEY_SPEC_REQKEY_AUTH_KEY | KEY_SPEC_REQUESTOR_KEYRING => return Err(LxError::ENOKEY),
            id if id > 0 => {
                let key = find_key(id).ok_or(LxError::ENOKEY)?;
                let possessed = self.possesses(&key);
                (key, possessed)
            }
            _ => return Err(LxError::EINVAL),
        };
        if let Some(need) = need {
            if how.partial {
                key.validate()?;
            } else if let Some(e) = key.negative() {
                return Err(e);
            }
            if !key.permits(&self.creds, possessed, need) {
                return Err(LxError::EACCES);
            }
        }
        Ok((key, possessed))
    }

    /// Whether `key` is one of the caller's keyrings or can be reached from
    /// them through keyrings it may search (`lookup_user_key_possessed`).
    pub fn possesses(&self, key: &Key) -> bool {
        let roots = self.roots();
        roots
            .iter()
            .any(|r| core::ptr::eq(&**r, key) || self.search_ptr(r, key, 0))
    }

    fn search_ptr(&self, ring: &Arc<Key>, target: &Key, depth: usize) -> bool {
        if depth > MAX_DEPTH || ring.validate().is_err() {
            return false;
        }
        for k in ring.links() {
            if !k.permits(&self.creds, true, KeyNeed::Search) {
                continue;
            }
            if core::ptr::eq(&*k, target) {
                return true;
            }
            if k.is_keyring() && self.search_ptr(&k, target, depth + 1) {
                return true;
            }
        }
        false
    }

    /// `keyring_search`: the first key of `type_name` and `desc` under
    /// `ring` the caller may search, depth first. A negative match answers
    /// its error; revoked and expired ones are passed over, and their error
    /// is the answer if nothing better turns up (`EAGAIN` for nothing).
    pub fn search(
        &self,
        ring: &Arc<Key>,
        possessed: bool,
        type_name: &str,
        desc: &str,
    ) -> LxResult<Arc<Key>> {
        let mut skipped = LxError::EAGAIN;
        match self.search_in(ring, possessed, type_name, desc, 0, &mut skipped)? {
            Some(k) => Ok(k),
            None => Err(skipped),
        }
    }

    fn search_in(
        &self,
        ring: &Arc<Key>,
        possessed: bool,
        type_name: &str,
        desc: &str,
        depth: usize,
        skipped: &mut LxError,
    ) -> LxResult<Option<Arc<Key>>> {
        if depth > MAX_DEPTH || ring.validate().is_err() {
            return Ok(None);
        }
        if !ring.permits(&self.creds, possessed, KeyNeed::Search) {
            return Ok(None);
        }
        let links = ring.links();
        for k in links.iter() {
            if k.type_name() != type_name || k.description != desc {
                continue;
            }
            if !k.permits(&self.creds, possessed, KeyNeed::Search) {
                continue;
            }
            if let Err(e) = k.validate() {
                *skipped = e;
                continue;
            }
            if let Some(e) = k.negative() {
                return Err(e);
            }
            return Ok(Some(k.clone()));
        }
        for k in links.iter().filter(|k| k.is_keyring()) {
            if let Some(found) =
                self.search_in(k, possessed, type_name, desc, depth + 1, skipped)?
            {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// `search_process_keyrings`: the thread, process and session (or user
    /// session) keyrings in turn.
    pub fn search_process(&self, type_name: &str, desc: &str) -> LxResult<Arc<Key>> {
        let mut err = None;
        for r in self.roots() {
            match self.search(&r, true, type_name, desc) {
                Ok(k) => return Ok(k),
                Err(LxError::EAGAIN) | Err(LxError::ENOKEY) => {}
                Err(e) => err = err.or(Some(e)),
            }
        }
        Err(err.unwrap_or(LxError::ENOKEY))
    }

    /// `add_key`: a new key of `ktype` in `ring`, or the one there of the
    /// same type and description updated if the type can be.
    pub fn add_key(
        &mut self,
        ktype: &'static dyn KeyType,
        description: Option<&str>,
        data: &[u8],
        ring: &Arc<Key>,
        ring_possessed: bool,
    ) -> LxResult<Arc<Key>> {
        ring.check_keyring()?;
        let prep = ktype.preparse(data, self)?;
        let description: String = match (description, &prep.description) {
            (Some(d), _) => d.into(),
            (None, Some(d)) => d.clone(),
            (None, None) => return Err(LxError::EINVAL),
        };
        ktype.vet_description(&description)?;
        ring.validate()?;
        // A restricted keyring is asked before anything is made.
        if let Some(Restriction::RejectAll) = ring.state.lock().restriction.clone() {
            return Err(LxError::EPERM);
        }
        if !ring.permits(&self.creds, ring_possessed, KeyNeed::Write) {
            return Err(LxError::EACCES);
        }
        if ktype.can_update() {
            if let Some(old) = ring.find_link(ktype.name(), &description) {
                let usable = old.validate().is_ok() && old.negative().is_none();
                if usable && old.permits(&self.creds, ring_possessed, KeyNeed::Write) {
                    old.update(data, self)?;
                    return Ok(old);
                }
            }
        }
        let mut perm =
            KEY_POS_VIEW | KEY_POS_SEARCH | KEY_POS_LINK | KEY_POS_SETATTR | KEY_USR_VIEW;
        if ktype.can_read() || ktype.name() == "keyring" {
            perm |= KEY_POS_READ;
        }
        if ktype.can_update() || ktype.name() == "keyring" {
            perm |= KEY_POS_WRITE;
        }
        let key = alloc_key(
            ktype,
            &description,
            self.creds.fsuid,
            self.creds.fsgid,
            perm,
            Charge::InQuota,
            prep.payload,
            prep.quotalen,
            false,
        )?;
        if let Some(e) = prep.expiry {
            key.set_timeout(e.max(1));
        }
        ring.check_link(&key)?;
        ring.link_unchecked(key.clone());
        Ok(key)
    }

    /// `request_key`: a key of `type_name` and `desc` from the caller's
    /// keyrings, linked into `dest` when found. With `callout` and nothing
    /// found, one is made for `/sbin/request-key` to fill in; there is no
    /// such upcall here, so it is negated at once and linked where
    /// `request_key` links what it makes (`ENOKEY`).
    pub fn request_key(
        &mut self,
        ktype: &'static dyn KeyType,
        desc: &str,
        callout: Option<&[u8]>,
        dest: Option<Arc<Key>>,
    ) -> LxResult<Arc<Key>> {
        match self.search_process(ktype.name(), desc) {
            Ok(key) => {
                if let Some(dest) = dest {
                    // Found through the caller's own keyrings, so possessed:
                    // asking again could race a `KEYCTL_CLEAR` of the ring
                    // it was found in (request_key03).
                    if !key.permits(&self.creds, true, KeyNeed::Link) {
                        return Err(LxError::EACCES);
                    }
                    dest.link(key.clone())?;
                }
                return Ok(key);
            }
            Err(LxError::ENOKEY) => {}
            Err(e) => return Err(e),
        }
        if callout.is_none() {
            return Err(LxError::ENOKEY);
        }
        if ktype.name() == "keyring" {
            return Err(LxError::EPERM);
        }
        let dest = match dest {
            Some(d) => d,
            None => self.default_dest()?,
        };
        let possessed = self.possesses(&dest);
        if !dest.permits(&self.creds, possessed, KeyNeed::Write) {
            return Err(LxError::EACCES);
        }
        let key = alloc_key(
            ktype,
            desc,
            self.creds.fsuid,
            self.creds.fsgid,
            KEY_POS_ALL | KEY_USR_VIEW,
            Charge::InQuota,
            Payload::None,
            0,
            true,
        )?;
        key.set_timeout(NEGATIVE_TIMEOUT);
        dest.check_link(&key)?;
        dest.link_unchecked(key);
        Err(LxError::ENOKEY)
    }

    /// `construct_get_dest_keyring`: where `request_key` puts what it makes
    /// when the caller named nowhere.
    fn default_dest(&mut self) -> LxResult<Arc<Key>> {
        let mut which = self.keys.reqkey_default;
        if which == KEY_REQKEY_DEFL_DEFAULT || which == KEY_REQKEY_DEFL_REQUESTOR_KEYRING {
            which = KEY_REQKEY_DEFL_THREAD_KEYRING;
        }
        if which <= KEY_REQKEY_DEFL_THREAD_KEYRING {
            if let Some(k) = &self.keys.thread {
                return Ok(k.clone());
            }
        }
        if which <= KEY_REQKEY_DEFL_PROCESS_KEYRING {
            if let Some(k) = self.keys.process_keyring() {
                return Ok(k);
            }
        }
        if which <= KEY_REQKEY_DEFL_SESSION_KEYRING {
            if let Some(k) = &self.keys.session {
                return Ok(k.clone());
            }
        }
        if which <= KEY_REQKEY_DEFL_USER_SESSION_KEYRING && which != KEY_REQKEY_DEFL_USER_KEYRING {
            return Ok(user_session_keyring(&self.creds));
        }
        Ok(user_keyring(&self.creds))
    }

    /// `KEYCTL_SET_REQKEY_KEYRING`: the old setting; the thread or process
    /// keyring is made now if it is the new one (and kept if it exists).
    pub fn set_reqkey_keyring(&mut self, which: i32) -> LxResult<i32> {
        let old = self.keys.reqkey_default;
        match which {
            KEY_REQKEY_DEFL_NO_CHANGE => return Ok(old),
            KEY_REQKEY_DEFL_THREAD_KEYRING => {
                self.thread_keyring()?;
            }
            KEY_REQKEY_DEFL_PROCESS_KEYRING => {
                self.process_keyring()?;
            }
            KEY_REQKEY_DEFL_DEFAULT
            | KEY_REQKEY_DEFL_SESSION_KEYRING
            | KEY_REQKEY_DEFL_USER_KEYRING
            | KEY_REQKEY_DEFL_USER_SESSION_KEYRING
            | KEY_REQKEY_DEFL_REQUESTOR_KEYRING => {}
            _ => return Err(LxError::EINVAL),
        }
        self.keys.reqkey_default = which;
        Ok(old)
    }

    /// `KEYCTL_GET_PERSISTENT`: the persistent keyring of `uid` (the
    /// caller's for `None`), which outlives its sessions for
    /// `persistent_keyring_expiry` seconds after its last use.
    pub fn persistent_keyring(&mut self, uid: Option<u32>) -> LxResult<Arc<Key>> {
        static RINGS: Mutex<BTreeMap<u32, Arc<Key>>> = Mutex::new(BTreeMap::new());
        let me = self.creds.ruid;
        let uid = uid.unwrap_or(me);
        if uid != me
            && uid != self.creds.euid
            && uid != self.creds.suid
            && !self.creds.capable(super::CAP_SETUID)
        {
            return Err(LxError::EPERM);
        }
        let mut rings = RINGS.lock();
        let alive = rings.get(&uid).filter(|k| k.validate().is_ok()).cloned();
        let key = match alive {
            Some(k) => k,
            None => {
                let name = alloc::format!("_persistent.{}", uid);
                let k = new_keyring(
                    &name,
                    uid,
                    u32::MAX,
                    KEY_POS_ALL | KEY_USR_ALL,
                    Charge::Overrun,
                )?;
                rings.insert(uid, k.clone());
                k
            }
        };
        key.set_timeout(persistent_keyring_expiry());
        Ok(key)
    }
}

/// `type_name` as `add_key` and `request_key` take it from the caller: a
/// leading `.` names a kernel-only type (`EPERM`).
pub fn vet_type_name(name: &str) -> LxResult<()> {
    if name.is_empty() || name.len() >= 32 {
        return Err(LxError::EINVAL);
    }
    if name.starts_with('.') {
        return Err(LxError::EPERM);
    }
    Ok(())
}

/// The boxed restriction check of a type, for [`Restriction::Type`].
pub fn restriction_check(
    type_name: &'static str,
    keyring: Option<Arc<Key>>,
    check: impl Fn(&Key) -> LxResult<()> + Send + Sync + 'static,
) -> Restriction {
    Restriction::Type {
        type_name,
        check: Arc::new(check),
        keyring,
    }
}

#[allow(dead_code)]
fn _assert_send(_: Box<dyn Any + Send + Sync>) {}
