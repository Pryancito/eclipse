//! The key types every kernel has: `keyring`, `user`, `logon`, `big_key`,
//! `dns_resolver`, `encrypted` (in [`super::encrypted`]) and `asymmetric`
//! (in [`super::asymmetric`]).

use alloc::string::String;
use alloc::vec::Vec;
use core::convert::TryInto;

use super::{Caller, KeyType, Payload, Prepared};
use crate::error::{LxError, LxResult};

/// `key_type_keyring`.
pub struct Keyring;
pub static KEYRING: Keyring = Keyring;

impl KeyType for Keyring {
    fn name(&self) -> &'static str {
        "keyring"
    }
    /// A keyring is made empty: any payload is `EINVAL`.
    fn preparse(&self, data: &[u8], _caller: &Caller) -> LxResult<Prepared> {
        if !data.is_empty() {
            return Err(LxError::EINVAL);
        }
        Ok(Prepared {
            payload: Payload::Ring(Vec::new()),
            quotalen: 0,
            description: None,
            expiry: None,
        })
    }
}

/// `user_preparse`: 1 to 32767 bytes.
fn user_bytes(data: &[u8], max: usize) -> LxResult<Prepared> {
    if data.is_empty() || data.len() > max {
        return Err(LxError::EINVAL);
    }
    Ok(Prepared::bytes(data))
}

fn read_bytes(payload: &Payload) -> LxResult<Vec<u8>> {
    match payload {
        Payload::Bytes(b) => Ok(b.clone()),
        _ => Err(LxError::EKEYREVOKED),
    }
}

/// `key_type_user`: a blob the owner reads back and updates.
pub struct User;
pub static USER: User = User;

impl KeyType for User {
    fn name(&self) -> &'static str {
        "user"
    }
    fn preparse(&self, data: &[u8], _caller: &Caller) -> LxResult<Prepared> {
        user_bytes(data, 32767)
    }
    fn can_update(&self) -> bool {
        true
    }
    fn update(&self, _old: &Payload, data: &[u8], _caller: &Caller) -> LxResult<Prepared> {
        user_bytes(data, 32767)
    }
    fn can_read(&self) -> bool {
        true
    }
    fn read(&self, payload: &Payload, _buflen: usize, _caller: &Caller) -> LxResult<Vec<u8>> {
        read_bytes(payload)
    }
}

/// `key_type_logon`: a `user` key userspace can put in but never read out,
/// described `<subtype>:<name>`.
pub struct Logon;
pub static LOGON: Logon = Logon;

impl KeyType for Logon {
    fn name(&self) -> &'static str {
        "logon"
    }
    fn vet_description(&self, desc: &str) -> LxResult<()> {
        match desc.find(':') {
            Some(i) if i > 0 => Ok(()),
            _ => Err(LxError::EINVAL),
        }
    }
    fn preparse(&self, data: &[u8], _caller: &Caller) -> LxResult<Prepared> {
        user_bytes(data, 32767)
    }
    fn can_update(&self) -> bool {
        true
    }
    fn update(&self, _old: &Payload, data: &[u8], _caller: &Caller) -> LxResult<Prepared> {
        user_bytes(data, 32767)
    }
}

/// `key_type_big_key`: up to 1 MiB. Linux keeps a large one in an
/// encrypted shmem file; here it is kernel memory all the same.
pub struct BigKey;
pub static BIG_KEY: BigKey = BigKey;

/// Linux keeps a big key of more than this in a file (`BIG_KEY_FILE_THRESHOLD`).
const BIG_KEY_FILE_THRESHOLD: usize = 1024;

impl KeyType for BigKey {
    fn name(&self) -> &'static str {
        "big_key"
    }
    fn preparse(&self, data: &[u8], _caller: &Caller) -> LxResult<Prepared> {
        user_bytes(data, 1024 * 1024)
    }
    fn can_update(&self) -> bool {
        true
    }
    fn update(&self, _old: &Payload, data: &[u8], _caller: &Caller) -> LxResult<Prepared> {
        user_bytes(data, 1024 * 1024)
    }
    fn can_read(&self) -> bool {
        true
    }
    fn read(&self, payload: &Payload, _buflen: usize, _caller: &Caller) -> LxResult<Vec<u8>> {
        read_bytes(payload)
    }
    fn describe(&self, payload: &Payload) -> String {
        match payload {
            Payload::Bytes(b) if b.len() > BIG_KEY_FILE_THRESHOLD => {
                alloc::format!(": {} [file]", b.len())
            }
            Payload::Bytes(b) => alloc::format!(": {} [buff]", b.len()),
            _ => String::new(),
        }
    }
}

/// `key_type_dns_resolver`: what a DNS upcall answered, as text or as the
/// binary server list (`dns_server_list_v1_header`). It cannot be updated.
pub struct DnsResolver;
pub static DNS_RESOLVER: DnsResolver = DnsResolver;

impl KeyType for DnsResolver {
    fn name(&self) -> &'static str {
        "dns_resolver"
    }
    fn vet_description(&self, desc: &str) -> LxResult<()> {
        if desc.is_empty() {
            return Err(LxError::EINVAL);
        }
        Ok(())
    }
    fn preparse(&self, data: &[u8], _caller: &Caller) -> LxResult<Prepared> {
        if data.len() <= 1 {
            return Err(LxError::EINVAL);
        }
        let mut prep = Prepared::bytes(data);
        if data[0] == 0 {
            // zero, content, version, source, status, nr_servers.
            if data.len() < 6 {
                return Err(LxError::EINVAL);
            }
            let (content, version, status) = (data[1], data[2], data[4]);
            if content != 0 || version != 1 {
                return Err(LxError::EINVAL);
            }
            // A failed lookup is kept a second (`DNS_LOOKUP_GOOD` is 1).
            if status != 1 {
                prep.expiry = Some(1);
            }
        }
        Ok(prep)
    }
    fn can_read(&self) -> bool {
        true
    }
    fn read(&self, payload: &Payload, _buflen: usize, _caller: &Caller) -> LxResult<Vec<u8>> {
        read_bytes(payload)
    }
}

/// The types every kernel has, in the order `add_key` meets them.
pub fn builtin() -> [&'static dyn KeyType; 8] {
    [
        &FSCRYPT_PROVISIONING,
        &KEYRING,
        &USER,
        &LOGON,
        &BIG_KEY,
        &DNS_RESOLVER,
        &super::encrypted::ENCRYPTED,
        &super::asymmetric::ASYMMETRIC,
    ]
}

/// `key_type_fscrypt_provisioning`: a raw fscrypt key that
/// `FS_IOC_ADD_ENCRYPTION_KEY` takes by its serial (`key_id`), so the key
/// need not pass through the caller's memory again. The payload is
/// `struct fscrypt_provisioning_key_payload`: the key specifier type
/// (1 descriptor, 2 identifier), flags (only `HW_WRAPPED`, 1) and 16 to
/// 64 raw bytes. Never read back.
pub struct FscryptProvisioning;
pub static FSCRYPT_PROVISIONING: FscryptProvisioning = FscryptProvisioning;

impl KeyType for FscryptProvisioning {
    fn name(&self) -> &'static str {
        "fscrypt-provisioning"
    }
    fn preparse(&self, data: &[u8], _caller: &Caller) -> LxResult<Prepared> {
        if data.len() < 8 {
            return Err(LxError::EINVAL);
        }
        let kind = u32::from_le_bytes(data[..4].try_into().unwrap());
        let flags = u32::from_le_bytes(data[4..8].try_into().unwrap());
        // A hardware-wrapped key can be longer, but there is no inline
        // encryption hardware to unwrap one.
        let raw = data.len() - 8;
        if !(16..=64).contains(&raw) || !(kind == 1 || kind == 2) || flags & !1 != 0 {
            return Err(LxError::EINVAL);
        }
        Ok(Prepared::bytes(data))
    }
    fn describe(&self, payload: &Payload) -> String {
        match payload {
            Payload::Bytes(b) if b.len() >= 4 => {
                alloc::format!(
                    ": {} [{}]",
                    b.len(),
                    u32::from_le_bytes(b[..4].try_into().unwrap())
                )
            }
            _ => String::new(),
        }
    }
}
