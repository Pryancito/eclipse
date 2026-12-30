//! `keyctl(2)`, `add_key(2)` and `request_key(2)` over the keys of
//! `linux_object::process::keys`: the session keyring a thread has, joins
//! and describes, the permission word of a key, and keyrings' links
//! (`asymmetric` keys and keyrings added, linked, cleared, read).
//! `request_key` finds nothing: no key type here has an upcall.

use super::*;
use alloc::sync::Arc;
use alloc::vec::Vec;
use linux_object::process::keys::{self, Key, KeyNeed};
use linux_object::thread::ThreadExt;

const KEYCTL_GET_KEYRING_ID: usize = 0;
const KEYCTL_JOIN_SESSION_KEYRING: usize = 1;
const KEYCTL_SETPERM: usize = 5;
const KEYCTL_DESCRIBE: usize = 6;
const KEYCTL_CLEAR: usize = 7;
const KEYCTL_LINK: usize = 8;
const KEYCTL_READ: usize = 11;
const KEYCTL_SESSION_TO_PARENT: usize = 18;

const KEY_SPEC_THREAD_KEYRING: i32 = -1;
const KEY_SPEC_PROCESS_KEYRING: i32 = -2;
const KEY_SPEC_SESSION_KEYRING: i32 = -3;
const KEY_SPEC_USER_KEYRING: i32 = -4;
const KEY_SPEC_USER_SESSION_KEYRING: i32 = -5;

impl Syscall<'_> {
    /// `keyctl(operation, ...)`.
    pub fn sys_keyctl(&self, op: usize, a2: usize, a3: usize, a4: usize) -> SysResult {
        match op {
            KEYCTL_GET_KEYRING_ID => {
                let (key, _) = self.key_for(a2 as i32, KeyNeed::Search)?;
                Ok(key.serial() as usize)
            }
            KEYCTL_JOIN_SESSION_KEYRING => {
                let name = if a2 == 0 {
                    None
                } else {
                    Some(UserInPtr::<u8>::from(a2).as_c_str()?)
                };
                let key = keys::join_session_keyring(
                    &self.linux_process().credentials(),
                    name.as_deref(),
                );
                let serial = key.serial();
                self.thread.lock_linux().session_keyring = Some(key);
                Ok(serial as usize)
            }
            KEYCTL_SETPERM => {
                let (key, _) = self.key_for(a2 as i32, KeyNeed::SetAttr)?;
                key.set_perm(&self.linux_process().credentials(), a3 as u32)?;
                Ok(0)
            }
            KEYCTL_CLEAR => {
                let (key, _) = self.key_for(a2 as i32, KeyNeed::Write)?;
                key.clear()?;
                Ok(0)
            }
            KEYCTL_LINK => {
                let (key, _) = self.key_for(a2 as i32, KeyNeed::Link)?;
                let (ring, _) = self.key_for(a3 as i32, KeyNeed::Write)?;
                ring.link(key)?;
                Ok(0)
            }
            // A keyring reads as the serials it holds (`keyring_read`).
            KEYCTL_READ => {
                let (key, _) = self.key_for(a2 as i32, KeyNeed::Read)?;
                let keys = key.keys().ok_or(LxError::EOPNOTSUPP)?;
                let mut text = Vec::with_capacity(keys.len() * 4);
                for k in keys {
                    text.extend_from_slice(&k.serial().to_ne_bytes());
                }
                if a3 != 0 && a4 >= text.len() {
                    UserOutPtr::<u8>::from(a3).write_array(&text)?;
                }
                Ok(text.len())
            }
            KEYCTL_DESCRIBE => {
                let (key, _) = self.key_for(a2 as i32, KeyNeed::View)?;
                let mut text = key.describe().into_bytes();
                text.push(0);
                if a3 != 0 && a4 >= text.len() {
                    UserOutPtr::<u8>::from(a3).write_array(&text)?;
                }
                Ok(text.len())
            }
            // `keyctl_session_to_parent`: the parent's thread takes this
            // thread's session keyring, and nothing else of its
            // credentials (its Landlock domain stays its own,
            // `hook_cred_transfer`). Init, or a parent of other ids, is
            // `EPERM`.
            KEYCTL_SESSION_TO_PARENT => {
                let parent = self.linux_process().parent().ok_or(LxError::EPERM)?;
                if parent.id() == 1 {
                    return Err(LxError::EPERM);
                }
                let mine = self.linux_process().credentials();
                let theirs = parent.linux().credentials();
                if theirs.euid != mine.euid
                    || theirs.ruid != mine.euid
                    || theirs.suid != mine.euid
                    || theirs.egid != mine.egid
                    || theirs.rgid != mine.egid
                    || theirs.sgid != mine.egid
                {
                    return Err(LxError::EPERM);
                }
                let key = self.thread.lock_linux().session_keyring.clone();
                if let Some(t) = parent.threads().first() {
                    t.lock_linux().session_keyring = key;
                }
                Ok(0)
            }
            _ => Err(LxError::EOPNOTSUPP),
        }
    }

    /// `add_key(type, description, payload, plen, keyring)`.
    pub fn sys_add_key(
        &self,
        ty: usize,
        desc: usize,
        payload: usize,
        plen: usize,
        ring: i32,
    ) -> SysResult {
        let ty = UserInPtr::<u8>::from(ty).as_c_str()?;
        if ty.starts_with('.') {
            return Err(LxError::EPERM);
        }
        let desc = if desc == 0 {
            alloc::string::String::new()
        } else {
            UserInPtr::<u8>::from(desc).as_c_str()?.into()
        };
        if plen > 1 << 20 {
            return Err(LxError::E2BIG);
        }
        let data = if plen == 0 {
            Vec::new()
        } else {
            UserInPtr::<u8>::from(payload).read_array(plen)?
        };
        let (ring, _) = self.key_for(ring, KeyNeed::Write)?;
        let creds = self.linux_process().credentials();
        let key = keys::add_key(&creds, &ty, &desc, &data, &ring)?;
        Ok(key.serial() as usize)
    }

    /// `request_key(type, description, ...)`: no key type here can make a
    /// key on request, and a keyring is never made so (`EPERM` on Linux
    /// too, which keyutils takes as "not found" and goes to `/proc/keys`).
    pub fn sys_request_key(&self, ty: usize, desc: usize) -> SysResult {
        let ty = UserInPtr::<u8>::from(ty).as_c_str()?;
        let _ = UserInPtr::<u8>::from(desc).as_c_str()?;
        if ty == "keyring" {
            return Err(LxError::EPERM);
        }
        Err(LxError::ENOKEY)
    }

    /// The key `id` names for this thread and whether the thread possesses
    /// it, once it may do `need` to it (`lookup_user_key`): `EACCES` if it
    /// may not, `ENOKEY` for a key that is not there, `EINVAL` for a
    /// special id that means nothing.
    fn key_for(&self, id: i32, need: KeyNeed) -> LxResult<(Arc<Key>, bool)> {
        let creds = self.linux_process().credentials();
        let session = self
            .thread
            .lock_linux()
            .session_keyring
            .clone()
            .unwrap_or_else(|| keys::user_session_keyring(&creds));
        let (key, possessed) = match id {
            KEY_SPEC_SESSION_KEYRING => (session, true),
            KEY_SPEC_USER_SESSION_KEYRING => (keys::user_session_keyring(&creds), true),
            KEY_SPEC_USER_KEYRING => (keys::user_keyring(&creds), true),
            KEY_SPEC_THREAD_KEYRING | KEY_SPEC_PROCESS_KEYRING => return Err(LxError::ENOKEY),
            id if id > 0 => {
                let key = keys::find_key(id).ok_or(LxError::ENOKEY)?;
                let possessed = key.serial() == session.serial();
                (key, possessed)
            }
            _ => return Err(LxError::EINVAL),
        };
        if !key.permits(&creds, possessed, need) {
            return Err(LxError::EACCES);
        }
        Ok((key, possessed))
    }
}
