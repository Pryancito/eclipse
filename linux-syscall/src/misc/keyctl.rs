//! `keyctl(2)` over the keyrings of `linux_object::process::keys`: the
//! session keyring a thread has, joins and describes, and the permission
//! word of a keyring. `add_key` and `request_key`, and keys that are not
//! keyrings, are not here.

use super::*;
use alloc::sync::Arc;
use linux_object::process::keys::{self, Key, KeyNeed};
use linux_object::thread::ThreadExt;

const KEYCTL_GET_KEYRING_ID: usize = 0;
const KEYCTL_JOIN_SESSION_KEYRING: usize = 1;
const KEYCTL_SETPERM: usize = 5;
const KEYCTL_DESCRIBE: usize = 6;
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
