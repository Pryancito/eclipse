//! `add_key(2)`, `request_key(2)` and `keyctl(2)` over the key retention
//! service of `linux_object::process::keys`.
//!
//! Each call takes the calling thread's keyrings out of its credentials,
//! works on them through a [`Caller`] (a lookup may make the thread or
//! process keyring, or install a session keyring), and puts them back.

use super::*;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::convert::TryInto;
use linux_object::process::keys::{
    self, dh, Caller, Key, KeyNeed, CREATE, CREATE_PARTIAL, KEY_MAX_DESC_SIZE, PARTIAL, PLAIN,
};
use linux_object::thread::ThreadExt;

const KEYCTL_GET_KEYRING_ID: usize = 0;
const KEYCTL_JOIN_SESSION_KEYRING: usize = 1;
const KEYCTL_UPDATE: usize = 2;
const KEYCTL_REVOKE: usize = 3;
const KEYCTL_CHOWN: usize = 4;
const KEYCTL_SETPERM: usize = 5;
const KEYCTL_DESCRIBE: usize = 6;
const KEYCTL_CLEAR: usize = 7;
const KEYCTL_LINK: usize = 8;
const KEYCTL_UNLINK: usize = 9;
const KEYCTL_SEARCH: usize = 10;
const KEYCTL_READ: usize = 11;
const KEYCTL_INSTANTIATE: usize = 12;
const KEYCTL_NEGATE: usize = 13;
const KEYCTL_SET_REQKEY_KEYRING: usize = 14;
const KEYCTL_SET_TIMEOUT: usize = 15;
const KEYCTL_ASSUME_AUTHORITY: usize = 16;
const KEYCTL_GET_SECURITY: usize = 17;
const KEYCTL_SESSION_TO_PARENT: usize = 18;
const KEYCTL_REJECT: usize = 19;
const KEYCTL_INSTANTIATE_IOV: usize = 20;
const KEYCTL_INVALIDATE: usize = 21;
const KEYCTL_GET_PERSISTENT: usize = 22;
const KEYCTL_DH_COMPUTE: usize = 23;
const KEYCTL_PKEY_QUERY: usize = 24;
const KEYCTL_PKEY_ENCRYPT: usize = 25;
const KEYCTL_PKEY_VERIFY: usize = 28;
const KEYCTL_RESTRICT_KEYRING: usize = 29;
const KEYCTL_MOVE: usize = 30;
const KEYCTL_CAPABILITIES: usize = 31;
const KEYCTL_WATCH_KEY: usize = 32;

const KEYCTL_MOVE_EXCL: usize = 1;

/// `PAGE_SIZE`: the longest update payload, callout and restriction.
const PAGE_SIZE: usize = 4096;

/// `KEYCTL_CAPABILITIES`: capabilities, persistent keyrings,
/// Diffie-Hellman, big keys, invalidate, restrict and move.
const CAPS: [u8; 2] = [0x01 | 0x02 | 0x04 | 0x10 | 0x20 | 0x40 | 0x80, 0];

/// `key_get_type_from_user`: `EFAULT`, `EINVAL` for an empty or too long
/// name, `EPERM` for a name of the kernel's own (`.`).
fn type_from_user(ptr: usize) -> LxResult<String> {
    let bytes = UserInPtr::<u8>::from(ptr).as_c_bytes()?;
    let name = String::from_utf8(bytes).map_err(|_| LxError::EINVAL)?;
    keys::vet_type_name(&name)?;
    Ok(name)
}

/// `strndup_user(ptr, max)`: `EINVAL` for a string of `max` bytes or more.
fn string_from_user(ptr: usize, max: usize) -> LxResult<String> {
    let bytes = UserInPtr::<u8>::from(ptr).as_c_bytes()?;
    if bytes.len() >= max {
        return Err(LxError::EINVAL);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// What a call that tells the caller how long something is does with a
/// buffer: copy it only when all of it fits, answer its length.
fn copy_out_whole(data: &[u8], buf: usize, buflen: usize) -> SysResult {
    if buf != 0 && buflen >= data.len() {
        UserOutPtr::<u8>::from(buf).write_array(data)?;
    }
    Ok(data.len())
}

impl Syscall<'_> {
    /// The calling thread as the key service sees it.
    fn key_caller(&self) -> Caller {
        Caller {
            creds: self.linux_process().credentials(),
            keys: self.thread.lock_linux().keys.clone(),
        }
    }

    /// Put back what a call made of the thread's keyrings.
    fn key_done(&self, caller: Caller) {
        self.thread.lock_linux().keys = caller.keys;
    }

    /// Run `f` with the calling thread's keyrings, and keep what it made of
    /// them whatever it answers.
    fn with_keys<R>(&self, f: impl FnOnce(&mut Caller) -> R) -> R {
        let mut caller = self.key_caller();
        let r = f(&mut caller);
        self.key_done(caller);
        r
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
        if plen > 1024 * 1024 - 1 {
            return Err(LxError::EINVAL);
        }
        let ty = type_from_user(ty)?;
        let desc = if desc == 0 {
            None
        } else {
            let d = string_from_user(desc, KEY_MAX_DESC_SIZE)?;
            if d.starts_with('.') && ty.starts_with("keyring") {
                return Err(LxError::EPERM);
            }
            (!d.is_empty()).then_some(d)
        };
        let data = if plen == 0 {
            Vec::new()
        } else {
            UserInPtr::<u8>::from(payload).read_array(plen)?
        };
        self.with_keys(|c| {
            let (ring, possessed) = c.lookup(ring, CREATE, Some(KeyNeed::Write))?;
            let ktype = keys::type_lookup(&ty).map_err(|_| LxError::ENODEV)?;
            let key = c.add_key(ktype, desc.as_deref(), &data, &ring, possessed)?;
            Ok(key.serial() as usize)
        })
    }

    /// `request_key(type, description, callout_info, dest_keyring)`.
    pub fn sys_request_key(&self, ty: usize, desc: usize, callout: usize, dest: i32) -> SysResult {
        let ty = type_from_user(ty)?;
        let desc = string_from_user(desc, KEY_MAX_DESC_SIZE)?;
        let callout = if callout == 0 {
            None
        } else {
            Some(string_from_user(callout, PAGE_SIZE)?.into_bytes())
        };
        self.with_keys(|c| {
            let dest = if dest != 0 {
                Some(c.lookup(dest, CREATE, Some(KeyNeed::Write))?.0)
            } else {
                None
            };
            let ktype = keys::type_lookup(&ty)?;
            let key = c.request_key(ktype, &desc, callout.as_deref(), dest)?;
            if let Some(e) = key.negative() {
                return Err(e);
            }
            Ok(key.serial() as usize)
        })
    }

    /// `keyctl(operation, ...)`.
    pub fn sys_keyctl(&self, op: usize, a2: usize, a3: usize, a4: usize, a5: usize) -> SysResult {
        let id = a2 as i32;
        match op {
            KEYCTL_GET_KEYRING_ID => self.with_keys(|c| {
                let how = if a3 != 0 { CREATE } else { PLAIN };
                Ok(c.lookup(id, how, Some(KeyNeed::Search))?.0.serial() as usize)
            }),
            KEYCTL_JOIN_SESSION_KEYRING => {
                let name = if a2 == 0 {
                    None
                } else {
                    Some(string_from_user(a2, KEY_MAX_DESC_SIZE)?)
                };
                self.with_keys(|c| {
                    let key = keys::join_session_keyring(&c.creds, name.as_deref())?;
                    c.keys.session = Some(key.clone());
                    Ok(key.serial() as usize)
                })
            }
            KEYCTL_UPDATE => {
                if a4 > PAGE_SIZE {
                    return Err(LxError::EINVAL);
                }
                let data = if a4 == 0 {
                    Vec::new()
                } else {
                    UserInPtr::<u8>::from(a3).read_array(a4)?
                };
                self.with_keys(|c| {
                    let (key, _) = c.lookup(id, PLAIN, Some(KeyNeed::Write))?;
                    key.update(&data, c)?;
                    Ok(0)
                })
            }
            KEYCTL_REVOKE => self.with_keys(|c| {
                let key = match c.lookup(id, PLAIN, Some(KeyNeed::Write)) {
                    Err(LxError::EACCES) => c.lookup(id, PLAIN, Some(KeyNeed::SetAttr))?.0,
                    r => r?.0,
                };
                key.revoke();
                Ok(0)
            }),
            KEYCTL_CHOWN => self.with_keys(|c| {
                let uid = (a3 as u32 != u32::MAX).then_some(a3 as u32);
                let gid = (a4 as u32 != u32::MAX).then_some(a4 as u32);
                let (key, _) = c.lookup(id, CREATE_PARTIAL, Some(KeyNeed::SetAttr))?;
                if uid.is_none() && gid.is_none() {
                    return Ok(0);
                }
                key.chown(&c.creds, uid, gid)?;
                Ok(0)
            }),
            KEYCTL_SETPERM => self.with_keys(|c| {
                let (key, _) = c.lookup(id, CREATE_PARTIAL, Some(KeyNeed::SetAttr))?;
                key.set_perm(&c.creds, a3 as u32)?;
                Ok(0)
            }),
            KEYCTL_DESCRIBE => {
                let text = self.with_keys(|c| {
                    let (key, _) = c.lookup(id, PARTIAL, Some(KeyNeed::View))?;
                    LxResult::Ok(key.describe())
                })?;
                let mut text = text.into_bytes();
                text.push(0);
                copy_out_whole(&text, a3, a4)
            }
            KEYCTL_CLEAR => self.with_keys(|c| {
                let (key, _) = c.lookup(id, CREATE, Some(KeyNeed::Write))?;
                key.clear()?;
                Ok(0)
            }),
            KEYCTL_LINK => self.with_keys(|c| {
                let (ring, _) = c.lookup(a3 as i32, CREATE, Some(KeyNeed::Write))?;
                let (key, _) = c.lookup(id, CREATE, Some(KeyNeed::Link))?;
                ring.link(key)?;
                Ok(0)
            }),
            KEYCTL_UNLINK => self.with_keys(|c| {
                let (ring, _) = c.lookup(a3 as i32, PLAIN, Some(KeyNeed::Write))?;
                let (key, _) = c.lookup(id, PARTIAL, None)?;
                ring.unlink(&key)?;
                Ok(0)
            }),
            KEYCTL_MOVE => {
                if a5 & !KEYCTL_MOVE_EXCL != 0 {
                    return Err(LxError::EINVAL);
                }
                self.with_keys(|c| {
                    let (key, _) = c.lookup(id, PARTIAL, Some(KeyNeed::Link))?;
                    let (from, _) = c.lookup(a3 as i32, PLAIN, Some(KeyNeed::Write))?;
                    let (to, _) = c.lookup(a4 as i32, CREATE, Some(KeyNeed::Write))?;
                    key.move_to(&from, &to, a5 & KEYCTL_MOVE_EXCL != 0)?;
                    Ok(0)
                })
            }
            KEYCTL_SEARCH => {
                let ty = type_from_user(a3)?;
                let desc = string_from_user(a4, KEY_MAX_DESC_SIZE)?;
                self.with_keys(|c| {
                    let (ring, possessed) = c.lookup(id, PLAIN, Some(KeyNeed::Search))?;
                    let dest = if a5 as i32 != 0 {
                        Some(c.lookup(a5 as i32, CREATE, Some(KeyNeed::Write))?.0)
                    } else {
                        None
                    };
                    let ktype = keys::type_lookup(&ty)?;
                    let key = match c.search(&ring, possessed, ktype.name(), &desc) {
                        Err(LxError::EAGAIN) => return Err(LxError::ENOKEY),
                        r => r?,
                    };
                    if let Some(dest) = dest {
                        if !key.permits(&c.creds, possessed, KeyNeed::Link) {
                            return Err(LxError::EACCES);
                        }
                        dest.link(key.clone())?;
                    }
                    Ok(key.serial() as usize)
                })
            }
            KEYCTL_READ => {
                let data = self.with_keys(|c| {
                    let (key, possessed) = c.lookup(id, PLAIN, None)?;
                    // A key the caller may not read, it may still read if
                    // its keyrings reach it (`is_key_possessed`).
                    if !key.permits(&c.creds, possessed, KeyNeed::Read) && !possessed {
                        return Err(LxError::EACCES);
                    }
                    if let Some(e) = key.negative() {
                        return Err(e);
                    }
                    key.read(a4, c)
                })?;
                copy_out_whole(&data, a3, a4)
            }
            // No upcall gave this thread the authority to instantiate a key
            // (`request_key_auth`), so there is none to use.
            KEYCTL_INSTANTIATE | KEYCTL_INSTANTIATE_IOV | KEYCTL_NEGATE | KEYCTL_REJECT => {
                Err(LxError::EPERM)
            }
            KEYCTL_ASSUME_AUTHORITY => match id {
                0 => Ok(0),
                id if id < 0 => Err(LxError::EINVAL),
                _ => Err(LxError::ENOKEY),
            },
            KEYCTL_SET_REQKEY_KEYRING => {
                self.with_keys(|c| Ok(c.set_reqkey_keyring(id)? as isize as usize))
            }
            KEYCTL_SET_TIMEOUT => self.with_keys(|c| {
                let (key, _) = c.lookup(id, CREATE_PARTIAL, Some(KeyNeed::SetAttr))?;
                key.set_timeout(a3 as u32 as u64);
                Ok(0)
            }),
            // With no security module labelling keys, the label is empty:
            // one NUL. A key the caller may not view is `ENOKEY` (Linux looks
            // for an authorisation key next, and finds none).
            KEYCTL_GET_SECURITY => {
                self.with_keys(|c| match c.lookup(id, PARTIAL, Some(KeyNeed::View)) {
                    Err(LxError::EACCES) => Err(LxError::ENOKEY),
                    r => r.map(|_| ()),
                })?;
                if a3 != 0 && a4 > 0 {
                    UserOutPtr::<u8>::from(a3).write_array(&[0])?;
                }
                Ok(1)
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
                let key = self.thread.lock_linux().keys.session.clone();
                if let Some(t) = parent.threads().first() {
                    t.lock_linux().keys.session = key;
                }
                Ok(0)
            }
            KEYCTL_INVALIDATE => self.with_keys(|c| {
                let (key, _) = c.lookup(id, PLAIN, Some(KeyNeed::Search))?;
                key.invalidate();
                Ok(0)
            }),
            KEYCTL_GET_PERSISTENT => self.with_keys(|c| {
                let uid = (a2 as u32 != u32::MAX).then_some(a2 as u32);
                let (dest, _) = c.lookup(a3 as i32, CREATE, Some(KeyNeed::Write))?;
                let ring = c.persistent_keyring(uid)?;
                dest.link(ring.clone())?;
                Ok(ring.serial() as usize)
            }),
            KEYCTL_DH_COMPUTE => self.keyctl_dh_compute(a2, a3, a4, a5),
            KEYCTL_RESTRICT_KEYRING => {
                // `keyctl_restrict_keyring`: a type needs a restriction
                // (and none needs no type) before anything is looked at.
                if a3 != 0 && a4 == 0 {
                    return Err(LxError::EINVAL);
                }
                let ty = if a3 == 0 {
                    None
                } else {
                    Some(type_from_user(a3)?)
                };
                let restriction = if a4 == 0 {
                    None
                } else {
                    if ty.is_none() {
                        return Err(LxError::EINVAL);
                    }
                    Some(string_from_user(a4, PAGE_SIZE)?)
                };
                self.with_keys(|c| {
                    let (ring, _) = c.lookup(id, PLAIN, Some(KeyNeed::SetAttr))?;
                    if !ring.is_keyring() {
                        return Err(LxError::ENOTDIR);
                    }
                    let r = match ty {
                        None => keys::Restriction::RejectAll,
                        Some(t) => {
                            keys::type_lookup(&t)?.lookup_restriction(restriction.as_deref())?
                        }
                    };
                    ring.restrict(r)?;
                    Ok(0)
                })
            }
            // `keyctl_pkey_query(id, info, result)`: `a3` is reserved.
            KEYCTL_PKEY_QUERY => {
                if a3 != 0 {
                    return Err(LxError::EINVAL);
                }
                if a4 != 0 {
                    string_from_user(a4, PAGE_SIZE)?;
                }
                let q = self.with_keys(|c| {
                    let (key, _) = c.lookup(id, PLAIN, Some(KeyNeed::Search))?;
                    keys::asymmetric::pkey_query(&key)
                })?;
                // `struct keyctl_pkey_query`: two u32, four u16, ten u32 spare.
                let mut out = [0u8; 48];
                out[0..4].copy_from_slice(&q.supported_ops.to_ne_bytes());
                out[4..8].copy_from_slice(&q.key_size.to_ne_bytes());
                for (i, v) in [
                    q.max_data_size,
                    q.max_sig_size,
                    q.max_enc_size,
                    q.max_dec_size,
                ]
                .iter()
                .enumerate()
                {
                    out[8 + 2 * i..10 + 2 * i].copy_from_slice(&v.to_ne_bytes());
                }
                UserOutPtr::<u8>::from(a5).write_array(&out)?;
                Ok(0)
            }
            // Encrypting, decrypting, signing and verifying: not yet here.
            KEYCTL_PKEY_ENCRYPT..=KEYCTL_PKEY_VERIFY => self.with_keys(|c| {
                c.lookup(id, PLAIN, Some(KeyNeed::Search))?;
                Err(LxError::EOPNOTSUPP)
            }),
            KEYCTL_CAPABILITIES => {
                let n = CAPS.len().min(a3);
                if a2 != 0 && n > 0 {
                    UserOutPtr::<u8>::from(a2).write_array(&CAPS[..n])?;
                }
                Ok(CAPS.len())
            }
            // No watch queues (`CONFIG_KEY_NOTIFICATIONS`).
            KEYCTL_WATCH_KEY => Err(LxError::EOPNOTSUPP),
            _ => Err(LxError::EOPNOTSUPP),
        }
    }

    /// `KEYCTL_DH_COMPUTE(params, buffer, buflen, kdf)`.
    fn keyctl_dh_compute(&self, params: usize, buf: usize, buflen: usize, kdf: usize) -> SysResult {
        // struct keyctl_kdf_params { char *hashname; char *otherinfo;
        // u32 otherinfolen; u32 __spare[8]; }
        let kdf = if kdf == 0 {
            None
        } else {
            let raw: [u8; 48] = UserInPtr::<[u8; 48]>::from(kdf).read()?;
            if raw[20..48].iter().any(|&b| b != 0) {
                return Err(LxError::EINVAL);
            }
            let hashname = usize::from_ne_bytes(raw[0..8].try_into().unwrap());
            let otherinfo = usize::from_ne_bytes(raw[8..16].try_into().unwrap());
            let oilen = u32::from_ne_bytes(raw[16..20].try_into().unwrap()) as usize;
            if buflen > dh::KDF_MAX_OUTPUT || oilen > dh::KDF_MAX_OI {
                return Err(LxError::EMSGSIZE);
            }
            let name = string_from_user(hashname, 128)?;
            dh::check_hash(&name)?;
            let oi = if oilen == 0 {
                Vec::new()
            } else {
                UserInPtr::<u8>::from(otherinfo).read_array(oilen)?
            };
            Some((name, oi))
        };
        let p: [i32; 3] = UserInPtr::<[i32; 3]>::from(params).read()?;
        let (private, prime, base) = (p[0], p[1], p[2]);
        let (prime, base, private) = self.with_keys(|c| {
            let get = |c: &mut Caller, id: i32| -> LxResult<Vec<u8>> {
                let (key, _) = c
                    .lookup(id, PLAIN, Some(KeyNeed::Read))
                    .map_err(|_| LxError::ENOKEY)?;
                dh_data(&key)
            };
            LxResult::Ok((get(c, prime)?, get(c, base)?, get(c, private)?))
        })?;
        if buf == 0 && buflen != 0 {
            return Err(LxError::EINVAL);
        }
        let outlen = prime.len();
        if kdf.is_none() {
            if buflen == 0 {
                return Ok(outlen);
            }
            if outlen > buflen {
                return Err(LxError::EOVERFLOW);
            }
        }
        let secret = dh::compute(&prime, &base, &private)?;
        let out = match kdf {
            Some((name, oi)) => dh::kdf(&name, &secret, &oi, buflen),
            None => secret,
        };
        UserOutPtr::<u8>::from(buf).write_array(&out)?;
        Ok(out.len())
    }
}

/// `dh_data_from_key`: the payload of a `user` key (`EOPNOTSUPP` for any
/// other type).
fn dh_data(key: &Arc<Key>) -> LxResult<Vec<u8>> {
    if key.type_name() != "user" {
        return Err(LxError::EOPNOTSUPP);
    }
    key.validate()?;
    key.with_payload(|p| match p {
        keys::Payload::Bytes(b) => Ok(b.clone()),
        _ => Err(LxError::EKEYREVOKED),
    })
}
