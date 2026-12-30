//! `keyctl(2)`, for keyrings alone: which session keyring a process is in
//! (`KEYCTL_JOIN_SESSION_KEYRING`), the serial numbers of the special
//! keyrings (`KEYCTL_GET_KEYRING_ID`), and handing the session keyring to
//! the parent (`KEYCTL_SESSION_TO_PARENT`). This kernel keeps no keys, so
//! every other operation stays `ENOSYS`, as the whole call was: a program
//! that wants keys learns there are none the way it did before.
//!
//! A process is in the session keyring it joined, or else in the one its
//! parent is in, and so on up; one that nobody joined is in its user's
//! session keyring, as Linux puts a process whose credentials have none
//! (`lookup_user_key`, `KEY_SPEC_SESSION_KEYRING`).

use super::*;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Weak;
use core::sync::atomic::{AtomicI32, Ordering};
use lock::Mutex;

const KEYCTL_GET_KEYRING_ID: usize = 0;
const KEYCTL_JOIN_SESSION_KEYRING: usize = 1;
const KEYCTL_SESSION_TO_PARENT: usize = 18;

const KEY_SPEC_THREAD_KEYRING: i32 = -1;
const KEY_SPEC_PROCESS_KEYRING: i32 = -2;
const KEY_SPEC_SESSION_KEYRING: i32 = -3;
const KEY_SPEC_USER_KEYRING: i32 = -4;
const KEY_SPEC_USER_SESSION_KEYRING: i32 = -5;
const KEY_SPEC_GROUP_KEYRING: i32 = -6;
const KEY_SPEC_REQKEY_AUTH_KEY: i32 = -7;

struct Keyrings {
    /// The session keyring each process joined (or was handed).
    session: BTreeMap<u64, (Weak<Process>, i32)>,
    /// Named session keyrings, by owner and name.
    named: BTreeMap<(u32, String), i32>,
    /// Each user's keyring and user-session keyring.
    user: BTreeMap<u32, (i32, i32)>,
    /// Every keyring that exists, with its owner.
    all: BTreeMap<i32, u32>,
}

lazy_static::lazy_static! {
    static ref KEYRINGS: Mutex<Keyrings> = Mutex::new(Keyrings {
        session: BTreeMap::new(),
        named: BTreeMap::new(),
        user: BTreeMap::new(),
        all: BTreeMap::new(),
    });
}

/// Serial numbers: positive, never reused.
fn next_serial() -> i32 {
    static NEXT: AtomicI32 = AtomicI32::new(0x1a2b_0001);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl Keyrings {
    fn user_rings(&mut self, uid: u32) -> (i32, i32) {
        if let Some(r) = self.user.get(&uid) {
            return *r;
        }
        let r = (next_serial(), next_serial());
        self.all.insert(r.0, uid);
        self.all.insert(r.1, uid);
        self.user.insert(uid, r);
        r
    }

    /// The session keyring `proc` is in, if one was joined on its way up.
    fn session_of(&mut self, proc: &Arc<Process>) -> Option<i32> {
        self.session.retain(|_, (w, _)| w.strong_count() > 0);
        let mut at = Some(proc.clone());
        for _ in 0..4096 {
            let p = at?;
            if let Some((_, id)) = self.session.get(&p.id()) {
                return Some(*id);
            }
            at = p.linux().parent();
        }
        None
    }
}

impl Syscall<'_> {
    /// `keyctl(2)`.
    pub fn sys_keyctl(&self, op: usize, a1: usize, _a2: usize, _a3: usize, _a4: usize) -> SysResult {
        let proc = self.zircon_process().clone();
        let uid = self.linux_process().credentials().ruid;
        let mut k = KEYRINGS.lock();
        match op {
            KEYCTL_GET_KEYRING_ID => {
                let id = a1 as i32;
                let (user, user_session) = k.user_rings(uid);
                match id {
                    KEY_SPEC_SESSION_KEYRING => {
                        Ok(k.session_of(&proc).unwrap_or(user_session) as usize)
                    }
                    KEY_SPEC_USER_KEYRING => Ok(user as usize),
                    KEY_SPEC_USER_SESSION_KEYRING => Ok(user_session as usize),
                    // No thread or process keyring is ever made here.
                    KEY_SPEC_THREAD_KEYRING | KEY_SPEC_PROCESS_KEYRING => Err(LxError::ENOKEY),
                    KEY_SPEC_GROUP_KEYRING => Err(LxError::EINVAL),
                    KEY_SPEC_REQKEY_AUTH_KEY => Err(LxError::ENOKEY),
                    id if id > 0 => {
                        if k.all.contains_key(&id) {
                            Ok(id as usize)
                        } else {
                            Err(LxError::ENOKEY)
                        }
                    }
                    _ => Err(LxError::EINVAL),
                }
            }
            KEYCTL_JOIN_SESSION_KEYRING => {
                let name = UserInPtr::<u8>::from(a1);
                let id = if name.is_null() {
                    let id = next_serial();
                    k.all.insert(id, uid);
                    id
                } else {
                    drop(k);
                    let name = name.as_c_str()?;
                    if name.is_empty() {
                        return Err(LxError::EINVAL);
                    }
                    k = KEYRINGS.lock();
                    match k.named.get(&(uid, name.clone())) {
                        Some(id) => *id,
                        None => {
                            let id = next_serial();
                            k.all.insert(id, uid);
                            k.named.insert((uid, name), id);
                            id
                        }
                    }
                };
                k.session.insert(proc.id(), (Arc::downgrade(&proc), id));
                Ok(id as usize)
            }
            KEYCTL_SESSION_TO_PARENT => {
                let parent = self.linux_process().parent().ok_or(LxError::EPERM)?;
                // `keyctl_session_to_parent`: the parent must be the
                // caller's user's, and not the init process.
                let pc = parent.linux().credentials();
                if parent.id() == 1 || pc.euid != uid && pc.ruid != uid {
                    return Err(LxError::EPERM);
                }
                let (_, user_session) = k.user_rings(uid);
                let mine = k.session_of(&proc).unwrap_or(user_session);
                k.session.insert(parent.id(), (Arc::downgrade(&parent), mine));
                Ok(0)
            }
            _ => Err(LxError::ENOSYS),
        }
    }
}
