//! Keys (`security/keys`): what `keyctl(2)`, `add_key(2)` and
//! `/proc/keys` see.
//!
//! A key is a serial, a type, a description, an owner, a permission word
//! and what its type keeps: a keyring holds keys (links), an `asymmetric`
//! key an X.509 certificate's public key ([`fsverity::sig::Cert`]). The
//! kernel's own `.fs-verity` keyring ([`fs_verity_keyring`]) is the one
//! fs-verity's built-in signatures are checked against. A thread's session keyring is its own
//! ([`crate::thread::LinuxThread::session_keyring`]): a new thread and a
//! forked child start with their creator's, `KEYCTL_JOIN_SESSION_KEYRING`
//! gives the calling thread a new or a named one, and a thread that never
//! had one sees its user's session keyring (`_uid_ses.<uid>`).
//!
//! The permission word is Linux's: four bytes, possessor, user, group and
//! other, of view, read, write, search, link and setattr. The session
//! keyring of a thread is possessed by it: its possessor bits add to the
//! ones its user, group or other byte gives (`key_task_permission`).

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use lock::Mutex;

use super::Credentials;
use crate::error::{LxError, LxResult};

/// `KEY_POS_ALL`.
pub const KEY_POS_ALL: u32 = 0x3f00_0000;
/// `KEY_USR_VIEW`.
pub const KEY_USR_VIEW: u32 = 0x0001_0000;
/// `KEY_USR_READ`.
pub const KEY_USR_READ: u32 = 0x0002_0000;
/// `KEY_USR_SEARCH`.
pub const KEY_USR_SEARCH: u32 = 0x0008_0000;
/// `KEY_USR_LINK`.
pub const KEY_USR_LINK: u32 = 0x0010_0000;
/// `KEY_USR_ALL`.
pub const KEY_USR_ALL: u32 = 0x003f_0000;
/// `KEY_GRP_ALL`.
pub const KEY_GRP_ALL: u32 = 0x0000_3f00;
/// `KEY_OTH_ALL`.
pub const KEY_OTH_ALL: u32 = 0x0000_003f;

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

/// `KEY_POS_SEARCH`.
pub const KEY_POS_SEARCH: u32 = 0x0800_0000;
/// `KEY_USR_WRITE`.
pub const KEY_USR_WRITE: u32 = 0x0004_0000;
/// `KEY_USR_SETATTR`.
pub const KEY_USR_SETATTR: u32 = 0x0020_0000;

/// What a key's type keeps.
#[derive(Debug)]
pub enum Payload {
    /// A keyring: the keys linked into it, in link order.
    Keyring(Mutex<Vec<Arc<Key>>>),
    /// An `asymmetric` key: an X.509 certificate's public key.
    Asymmetric(Arc<fsverity::sig::Cert>),
}

/// A key.
#[derive(Debug)]
pub struct Key {
    serial: i32,
    description: String,
    uid: u32,
    gid: u32,
    perm: AtomicU32,
    payload: Payload,
}

impl Key {
    pub fn serial(&self) -> i32 {
        self.serial
    }

    pub fn perm(&self) -> u32 {
        self.perm.load(Ordering::Relaxed)
    }

    /// Its type's name.
    pub fn type_name(&self) -> &'static str {
        match self.payload {
            Payload::Keyring(_) => "keyring",
            Payload::Asymmetric(_) => "asymmetric",
        }
    }

    /// Its description.
    pub fn description(&self) -> &str {
        &self.description
    }

    /// The keys linked into it, when it is a keyring.
    pub fn keys(&self) -> Option<Vec<Arc<Key>>> {
        match &self.payload {
            Payload::Keyring(keys) => Some(keys.lock().clone()),
            _ => None,
        }
    }

    /// The certificates of the `asymmetric` keys linked into this keyring.
    pub fn certificates(&self) -> Vec<Arc<fsverity::sig::Cert>> {
        self.keys()
            .unwrap_or_default()
            .iter()
            .filter_map(|k| match &k.payload {
                Payload::Asymmetric(c) => Some(c.clone()),
                _ => None,
            })
            .collect()
    }

    /// `key_link`: link `key` into this keyring, in place of a key of the
    /// same type and description it held (`ENOTDIR` if it is no keyring).
    pub fn link(&self, key: Arc<Key>) -> LxResult<()> {
        let Payload::Keyring(keys) = &self.payload else {
            return Err(LxError::ENOTDIR);
        };
        let mut keys = keys.lock();
        keys.retain(|k| {
            k.serial != key.serial
                && !(k.type_name() == key.type_name() && k.description == key.description)
        });
        keys.push(key);
        Ok(())
    }

    /// `keyring_clear`: unlink every key (`ENOTDIR` if it is no keyring).
    pub fn clear(&self) -> LxResult<()> {
        match &self.payload {
            Payload::Keyring(keys) => {
                keys.lock().clear();
                Ok(())
            }
            _ => Err(LxError::ENOTDIR),
        }
    }

    /// `/proc/keys`' line for it (`proc_keys_show`), without the newline:
    /// serial, flags, usage, expiry, permissions, owner, type, and the
    /// type's description of it.
    pub fn proc_line(&self, usage: usize) -> String {
        let tail = match &self.payload {
            Payload::Keyring(keys) => match keys.lock().len() {
                0 => String::from(": empty"),
                n => alloc::format!(": {}", n),
            },
            Payload::Asymmetric(c) => alloc::format!(": X509.rsa{} []", c.bits()),
        };
        alloc::format!(
            "{:08x} I------ {:>5} perm {:08x} {:>5} {:>5} {:<9.9} {}{}",
            self.serial,
            usage,
            self.perm(),
            self.uid,
            self.gid,
            self.type_name(),
            self.description,
            tail
        )
    }

    /// `KEYCTL_DESCRIBE`'s text, without its final NUL:
    /// `<type>;<uid>;<gid>;<perm>;<description>`.
    pub fn describe(&self) -> String {
        alloc::format!(
            "{};{};{};{:08x};{}",
            self.type_name(),
            self.uid,
            self.gid,
            self.perm(),
            self.description
        )
    }

    /// `key_task_permission`: whether `creds` may do `need` to this key,
    /// `possessed` or not.
    pub fn permits(&self, creds: &Credentials, possessed: bool, need: KeyNeed) -> bool {
        let perm = self.perm();
        let mut kperm = if self.uid == creds.fsuid {
            perm >> 16
        } else if perm & KEY_GRP_ALL != 0
            && (self.gid == creds.fsgid || creds.groups.contains(&self.gid))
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

    /// `KEYCTL_SETPERM`: only the owner sets the word, and only to bits that
    /// mean something (`EINVAL`); the caller has already been allowed
    /// `SetAttr`.
    pub fn set_perm(&self, creds: &Credentials, perm: u32) -> LxResult<()> {
        if perm & !(KEY_POS_ALL | KEY_USR_ALL | KEY_GRP_ALL | KEY_OTH_ALL) != 0 {
            return Err(LxError::EINVAL);
        }
        if self.uid != creds.fsuid {
            return Err(LxError::EACCES);
        }
        self.perm.store(perm, Ordering::Relaxed);
        Ok(())
    }
}

/// Every key alive, by serial.
static KEYS: Mutex<BTreeMap<i32, Weak<Key>>> = Mutex::new(BTreeMap::new());
/// The next serial: Linux gives random ones, so a program cannot count on
/// any order; these start far from small numbers.
static NEXT_SERIAL: AtomicI32 = AtomicI32::new(0x1a2b_0000);
/// The users' session keyrings, kept for as long as the kernel runs.
static USER_SESSION: Mutex<BTreeMap<u32, Arc<Key>>> = Mutex::new(BTreeMap::new());
/// The users' user keyrings, the same way.
static USER_KEYRING: Mutex<BTreeMap<u32, Arc<Key>>> = Mutex::new(BTreeMap::new());

/// A new key owned by `uid`/`gid`.
fn new_key(uid: u32, gid: u32, description: &str, perm: u32, payload: Payload) -> Arc<Key> {
    let key = Arc::new(Key {
        serial: NEXT_SERIAL.fetch_add(1, Ordering::Relaxed),
        description: String::from(description),
        uid,
        gid,
        perm: AtomicU32::new(perm),
        payload,
    });
    let mut keys = KEYS.lock();
    keys.retain(|_, k| k.strong_count() > 0);
    keys.insert(key.serial, Arc::downgrade(&key));
    key
}

/// A new keyring owned by `creds`.
fn new_keyring(creds: &Credentials, description: &str, perm: u32) -> Arc<Key> {
    new_key(
        creds.fsuid,
        creds.fsgid,
        description,
        perm,
        Payload::Keyring(Mutex::new(Vec::new())),
    )
}

/// The kernel's `.fs-verity` keyring (`fsverity_init_signature`): root's,
/// searchable by its possessor, viewed, read, written, searched and set by
/// root.
pub fn fs_verity_keyring() -> Arc<Key> {
    static RING: Mutex<Option<Arc<Key>>> = Mutex::new(None);
    RING.lock()
        .get_or_insert_with(|| {
            new_key(
                0,
                0,
                ".fs-verity",
                KEY_POS_SEARCH
                    | KEY_USR_VIEW
                    | KEY_USR_READ
                    | KEY_USR_WRITE
                    | KEY_USR_SEARCH
                    | KEY_USR_SETATTR,
                Payload::Keyring(Mutex::new(Vec::new())),
            )
        })
        .clone()
}

/// `add_key(type, description, payload)` into `keyring` (which the caller
/// may write): an `asymmetric` key from a DER X.509 certificate (`EBADMSG`
/// if it is none; its own description when `description` is empty), or a
/// keyring. Any other type is `ENODEV`, as a type the kernel lacks.
pub fn add_key(
    creds: &Credentials,
    key_type: &str,
    description: &str,
    payload: &[u8],
    keyring: &Arc<Key>,
) -> LxResult<Arc<Key>> {
    // `key_create_or_update`'s default: possessor view, search, link and
    // setattr, user view; read for a type that can be read, write for one
    // that can be updated.
    const POS_BASE: u32 = 0x0100_0000 | KEY_POS_SEARCH | 0x1000_0000 | 0x2000_0000;
    let key = match key_type {
        "asymmetric" => {
            let cert = fsverity::sig::Cert::from_der(payload).map_err(|e| match e {
                fsverity::sig::SigError::NotSupported => LxError::ENOPKG,
                _ => LxError::EBADMSG,
            })?;
            let desc = if description.is_empty() {
                cert.description.clone()
            } else {
                String::from(description)
            };
            new_key(
                creds.fsuid,
                creds.fsgid,
                &desc,
                POS_BASE | KEY_USR_VIEW,
                Payload::Asymmetric(Arc::new(cert)),
            )
        }
        "keyring" => {
            if description.is_empty() {
                return Err(LxError::EINVAL);
            }
            if !payload.is_empty() {
                return Err(LxError::EINVAL);
            }
            new_keyring(
                creds,
                description,
                KEY_POS_ALL | KEY_USR_VIEW | KEY_USR_READ,
            )
        }
        _ => return Err(LxError::ENODEV),
    };
    keyring.link(key.clone())?;
    Ok(key)
}

/// Every key alive, in serial order (`/proc/keys`).
pub fn all_keys() -> Vec<Arc<Key>> {
    fs_verity_keyring();
    KEYS.lock().values().filter_map(Weak::upgrade).collect()
}

/// The key `serial`, if it is alive.
pub fn find_key(serial: i32) -> Option<Arc<Key>> {
    KEYS.lock().get(&serial).and_then(Weak::upgrade)
}

/// The session keyring of `uid` (`_uid_ses.<uid>`): what a thread that
/// never joined one has.
pub fn user_session_keyring(creds: &Credentials) -> Arc<Key> {
    per_user(&USER_SESSION, "_uid_ses", creds)
}

/// The user keyring of `uid` (`_uid.<uid>`).
pub fn user_keyring(creds: &Credentials) -> Arc<Key> {
    per_user(&USER_KEYRING, "_uid", creds)
}

fn per_user(map: &Mutex<BTreeMap<u32, Arc<Key>>>, prefix: &str, creds: &Credentials) -> Arc<Key> {
    map.lock()
        .entry(creds.fsuid)
        .or_insert_with(|| {
            let name = alloc::format!("{}.{}", prefix, creds.fsuid);
            new_keyring(creds, &name, KEY_POS_ALL | KEY_USR_ALL)
        })
        .clone()
}

/// `join_session_keyring`: the keyring a `KEYCTL_JOIN_SESSION_KEYRING`
/// gives the caller. With no name, a new anonymous one (`_ses`). With a
/// name, a keyring of that name the caller may search, or else a new one
/// of that name (Linux makes a second keyring of the same name rather than
/// fail when the first is not searchable).
pub fn join_session_keyring(creds: &Credentials, name: Option<&str>) -> Arc<Key> {
    let Some(name) = name else {
        return new_keyring(creds, "_ses", KEY_POS_ALL | KEY_USR_VIEW | KEY_USR_READ);
    };
    let found = KEYS
        .lock()
        .values()
        .filter_map(Weak::upgrade)
        .filter(|k| k.description == name && !k.description.starts_with('.'))
        .find(|k| k.permits(creds, false, KeyNeed::Search));
    found.unwrap_or_else(|| {
        new_keyring(
            creds,
            name,
            KEY_POS_ALL | KEY_USR_VIEW | KEY_USR_READ | KEY_USR_LINK,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds(uid: u32, gid: u32) -> Credentials {
        let mut c = Credentials::default();
        c.fsuid = uid;
        c.fsgid = gid;
        c.groups.clear();
        c
    }

    #[test]
    fn a_new_session_keyring_has_linux_default_permissions() {
        let me = creds(1000, 1000);
        let anon = join_session_keyring(&me, None);
        assert_eq!(anon.perm(), 0x3f03_0000);
        assert_eq!(
            anon.describe(),
            alloc::format!("keyring;1000;1000;3f030000;_ses")
        );
        let named = join_session_keyring(&me, Some("keys_test_default"));
        assert_eq!(named.perm(), 0x3f13_0000);
        assert!(find_key(named.serial()).is_some());
    }

    #[test]
    fn a_named_keyring_is_joined_only_when_searchable() {
        let me = creds(1001, 1001);
        let first = join_session_keyring(&me, Some("keys_test_join"));
        let second = join_session_keyring(&me, Some("keys_test_join"));
        assert_ne!(first.serial(), second.serial(), "not searchable: a new one");
        second
            .set_perm(&me, second.perm() | KEY_USR_SEARCH)
            .unwrap();
        let third = join_session_keyring(&me, Some("keys_test_join"));
        assert_eq!(third.serial(), second.serial());
    }

    #[test]
    fn the_permission_byte_follows_owner_then_group_then_other() {
        let owner = creds(1002, 50);
        let key = join_session_keyring(&owner, None);
        key.set_perm(&owner, 0x0000_0808).unwrap(); // group and other search
        assert!(
            !key.permits(&owner, false, KeyNeed::Search),
            "owner uses its own byte"
        );
        assert!(key.permits(&creds(7, 50), false, KeyNeed::Search));
        key.set_perm(&owner, 0x0000_0108).unwrap(); // group view, other search
        assert!(!key.permits(&creds(7, 50), false, KeyNeed::Search));
        assert!(key.permits(&creds(7, 51), false, KeyNeed::Search));
        key.set_perm(&owner, 0x0800_0000).unwrap();
        assert!(
            key.permits(&creds(7, 51), true, KeyNeed::Search),
            "possessor adds"
        );
        assert_eq!(key.set_perm(&creds(7, 51), 0), Err(LxError::EACCES));
        assert_eq!(key.set_perm(&owner, 0x4000_0000), Err(LxError::EINVAL));
    }

    /// What `keyctl padd asymmetric '' %keyring:.fs-verity < cert.der`
    /// and `keyctl clear %keyring:.fs-verity` do (xfstests' common/verity).
    #[test]
    fn a_certificate_goes_into_the_fs_verity_keyring_and_out() {
        let root = creds(0, 0);
        let ring = fs_verity_keyring();
        assert_eq!(ring.describe(), "keyring;0;0;082f0000;.fs-verity");
        assert!(ring.permits(&root, false, KeyNeed::Write));
        assert!(!ring.permits(&creds(1000, 1000), false, KeyNeed::View));
        let der = include_bytes!("../../../fsverity/tests/data/ca.der");
        assert_eq!(
            add_key(&root, "asymmetric", "", b"foobarbaz", &ring).unwrap_err(),
            LxError::EBADMSG
        );
        let key = add_key(&root, "asymmetric", "", der, &ring).unwrap();
        assert!(key.description().starts_with("Internet Widgits Pty Ltd: "));
        assert!(key.describe().starts_with("asymmetric;0;0;39010000;"));
        assert_eq!(ring.certificates().len(), 1);
        assert!(
            ring.proc_line(1).ends_with(".fs-verity: 1"),
            "{}",
            ring.proc_line(1)
        );
        // The same certificate again replaces it.
        add_key(&root, "asymmetric", "", der, &ring).unwrap();
        assert_eq!(ring.certificates().len(), 1);
        assert!(all_keys().iter().any(|k| k.serial() == ring.serial()));
        assert_eq!(
            add_key(&root, "user", "x", b"1", &ring).unwrap_err(),
            LxError::ENODEV
        );
        ring.clear().unwrap();
        assert!(ring.certificates().is_empty());
        assert!(ring.proc_line(1).ends_with(".fs-verity: empty"));
    }
}
