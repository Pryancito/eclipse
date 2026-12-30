//! Keyrings (`security/keys`): what `keyctl(2)` asks about the session
//! keyring of a thread.
//!
//! A key here is a keyring: a serial, a description, an owner and a
//! permission word. A thread's session keyring is its own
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

/// A keyring.
#[derive(Debug)]
pub struct Key {
    serial: i32,
    description: String,
    uid: u32,
    gid: u32,
    perm: AtomicU32,
}

impl Key {
    pub fn serial(&self) -> i32 {
        self.serial
    }

    pub fn perm(&self) -> u32 {
        self.perm.load(Ordering::Relaxed)
    }

    /// `KEYCTL_DESCRIBE`'s text, without its final NUL:
    /// `keyring;<uid>;<gid>;<perm>;<description>`.
    pub fn describe(&self) -> String {
        alloc::format!(
            "keyring;{};{};{:08x};{}",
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

/// A new keyring owned by `creds`.
fn new_keyring(creds: &Credentials, description: &str, perm: u32) -> Arc<Key> {
    let key = Arc::new(Key {
        serial: NEXT_SERIAL.fetch_add(1, Ordering::Relaxed),
        description: String::from(description),
        uid: creds.fsuid,
        gid: creds.fsgid,
        perm: AtomicU32::new(perm),
    });
    let mut keys = KEYS.lock();
    keys.retain(|_, k| k.strong_count() > 0);
    keys.insert(key.serial, Arc::downgrade(&key));
    key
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
}
