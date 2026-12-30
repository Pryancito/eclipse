//! `key_type_encrypted` (`security/keys/encrypted-keys/encrypted.c`): a
//! key whose secret the kernel makes (or is given, `CONFIG_USER_DECRYPTED_DATA`)
//! and only ever hands out encrypted, under a master key of type `user`
//! or `trusted`.
//!
//! The payload `add_key` takes is
//! `new [<format>] <master> <len> [<hex data>]` or
//! `load [<format>] <master> <len> <hex blob>`; `KEYCTL_UPDATE` takes
//! `update <master>`. A read gives `<format> <master> <len> <hex blob>`,
//! where the blob is the IV, a zero byte, the data under AES-256-CBC with
//! the key `sha256("ENC_KEY\0" || master)`, and an HMAC-SHA256 under
//! `sha256("AUTH_KEY\0" || master)` of everything before it: byte for byte
//! Linux's, so a blob saved under Linux loads here and the other way round.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use aes::cipher::{generic_array::GenericArray, BlockDecrypt, BlockEncrypt, KeyInit};
use aes::Aes256;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use super::{Caller, KeyType, Payload, Prepared};
use crate::error::{LxError, LxResult};

const IV: usize = 16;
const HASH: usize = 32;
const MIN_DATA: usize = 20;
const MAX_DATA: usize = 4096;
const ECRYPTFS_KEY: usize = 64;
const ENC32_KEY: usize = 32;
/// `sizeof(struct ecryptfs_auth_tok)`: what an `ecryptfs` key charges.
const ECRYPTFS_AUTH_TOK: usize = 740;

/// What an encrypted key holds.
pub(super) struct Enc {
    format: String,
    master: String,
    /// The length as the caller wrote it (it is part of the HMAC).
    datalen: String,
    iv: [u8; IV],
    pub(super) data: Vec<u8>,
}

impl Enc {
    /// `datablob_len`: format, master and length with their NULs, the IV
    /// and its gap byte, and the encrypted data.
    fn datablob_len(&self) -> usize {
        self.format.len()
            + 1
            + self.master.len()
            + 1
            + self.datalen.len()
            + 1
            + IV
            + 1
            + round_up(self.data.len())
    }

    fn quotalen(&self) -> usize {
        let payload = if self.format == "ecryptfs" {
            ECRYPTFS_AUTH_TOK
        } else {
            self.data.len()
        };
        self.datablob_len() + payload + HASH + 1
    }
}

fn round_up(n: usize) -> usize {
    (n + 15) & !15
}

/// `valid_master_desc`: `user:<name>` or `trusted:<name>`; an update keeps
/// the kind.
fn valid_master(new: &str, old: Option<&str>) -> LxResult<()> {
    let prefix = if new.starts_with("trusted:") {
        "trusted:"
    } else if new.starts_with("user:") {
        "user:"
    } else {
        return Err(LxError::EINVAL);
    };
    if new.len() == prefix.len() {
        return Err(LxError::EINVAL);
    }
    if old.map_or(false, |o| !o.starts_with(prefix)) {
        return Err(LxError::EINVAL);
    }
    Ok(())
}

enum Cmd<'a> {
    New(Option<&'a str>),
    Load(&'a str),
    Update,
}

/// `datablob_parse`.
fn parse(text: &str, instantiate: bool) -> LxResult<(Cmd<'_>, Option<&str>, &str, Option<&str>)> {
    let mut words = text.split(|c| c == ' ' || c == '\t');
    let keyword = words.next().ok_or(LxError::EINVAL)?;
    let p = words.next().ok_or(LxError::EINVAL)?;
    let (format, master) = match p {
        "default" | "ecryptfs" | "enc32" => (Some(p), words.next().ok_or(LxError::EINVAL)?),
        _ => (None, p),
    };
    valid_master(master, None)?;
    let datalen = if instantiate {
        Some(words.next().ok_or(LxError::EINVAL)?)
    } else {
        None
    };
    let cmd = match keyword {
        "new" if instantiate => Cmd::New(words.next()),
        "load" if instantiate => Cmd::Load(words.next().ok_or(LxError::EINVAL)?),
        "update" if !instantiate => Cmd::Update,
        _ => return Err(LxError::EINVAL),
    };
    Ok((cmd, format, master, datalen))
}

fn hex_val(c: u8) -> LxResult<u8> {
    match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        b'A'..=b'F' => Ok(c - b'A' + 10),
        _ => Err(LxError::EINVAL),
    }
}

fn hex2bin(hex: &[u8], n: usize) -> LxResult<Vec<u8>> {
    if hex.len() < n * 2 {
        return Err(LxError::EINVAL);
    }
    (0..n)
        .map(|i| Ok(hex_val(hex[2 * i])? << 4 | hex_val(hex[2 * i + 1])?))
        .collect()
}

/// `get_derived_key`.
fn derived(kind: &str, master: &[u8]) -> [u8; HASH] {
    let mut buf = Vec::with_capacity(9 + master.len());
    buf.extend_from_slice(kind.as_bytes());
    buf.push(0);
    buf.extend_from_slice(master);
    let len = (b"AUTH_KEY".len() + 1 + master.len()).max(HASH);
    buf.resize(len, 0);
    Sha256::digest(&buf).into()
}

fn cbc(key: &[u8; HASH], iv: &[u8; IV], data: &mut [u8], encrypt: bool) {
    let cipher = Aes256::new(GenericArray::from_slice(key));
    let mut prev = *iv;
    for block in data.chunks_mut(16) {
        if encrypt {
            for (b, p) in block.iter_mut().zip(prev.iter()) {
                *b ^= p;
            }
            cipher.encrypt_block(GenericArray::from_mut_slice(block));
            prev.copy_from_slice(block);
        } else {
            let mut saved = [0u8; 16];
            saved.copy_from_slice(block);
            cipher.decrypt_block(GenericArray::from_mut_slice(block));
            for (b, p) in block.iter_mut().zip(prev.iter()) {
                *b ^= p;
            }
            prev = saved;
        }
    }
}

/// `request_master_key`: the payload of the `user` key named after
/// `user:` (a `trusted` master needs a TPM: `EINVAL`, as there is none).
fn master_key(enc: &Enc, caller: &Caller) -> LxResult<Vec<u8>> {
    let name = enc.master.strip_prefix("user:").ok_or(LxError::EINVAL)?;
    let key = caller.search_process("user", name)?;
    key.with_payload(|p| match p {
        Payload::Bytes(b) => Ok(b.clone()),
        _ => Err(LxError::EKEYREVOKED),
    })
}

/// The blob up to the HMAC: format, master, length (each NUL-ended), IV,
/// gap byte, encrypted data.
fn datablob(enc: &Enc, encrypted: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(enc.datablob_len());
    for s in [&enc.format, &enc.master, &enc.datalen] {
        b.extend_from_slice(s.as_bytes());
        b.push(0);
    }
    b.extend_from_slice(&enc.iv);
    b.push(0);
    b.extend_from_slice(encrypted);
    b
}

fn hmac(key: &[u8; HASH], data: &[u8]) -> [u8; HASH] {
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("any key length");
    m.update(data);
    m.finalize().into_bytes().into()
}

/// `encrypted_key_alloc` + `encrypted_init`.
fn instantiate(text: &str, caller: &Caller) -> LxResult<Enc> {
    let (cmd, format, master, datalen) = parse(text, true)?;
    let datalen = datalen.ok_or(LxError::EINVAL)?;
    let dlen: usize = datalen.parse().map_err(|_| LxError::EINVAL)?;
    if !(MIN_DATA..=MAX_DATA).contains(&dlen) {
        return Err(LxError::EINVAL);
    }
    if let Cmd::New(Some(data)) = cmd {
        if data.len() != dlen * 2 || !data.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(LxError::EINVAL);
        }
    }
    match format {
        Some("ecryptfs") if dlen != ECRYPTFS_KEY => return Err(LxError::EINVAL),
        Some("enc32") if dlen != ENC32_KEY => return Err(LxError::EINVAL),
        _ => {}
    }
    let mut enc = Enc {
        format: String::from(format.unwrap_or("default")),
        master: String::from(master),
        datalen: String::from(datalen),
        iv: [0; IV],
        data: alloc::vec![0; dlen],
    };
    match cmd {
        Cmd::Load(hex) => {
            let enclen = round_up(dlen);
            let hex = hex.as_bytes();
            if hex.len() != (IV + 1 + enclen + HASH) * 2 {
                return Err(LxError::EINVAL);
            }
            enc.iv.copy_from_slice(&hex2bin(hex, IV)?);
            let mut data = hex2bin(&hex[2 * IV + 2..], enclen)?;
            let mac = hex2bin(&hex[2 * (IV + 1 + enclen)..], HASH)?;
            let mkey = master_key(&enc, caller)?;
            let blob = datablob(&enc, &data);
            // A blob of the old format starts its HMAC at the master.
            let from = if format.is_none() {
                enc.format.len() + 1
            } else {
                0
            };
            if hmac(&derived("AUTH_KEY", &mkey), &blob[from..]) != mac[..] {
                return Err(LxError::EINVAL);
            }
            cbc(&derived("ENC_KEY", &mkey), &enc.iv, &mut data, false);
            data.truncate(dlen);
            enc.data = data;
        }
        Cmd::New(Some(data)) => {
            kernel_hal::rand::fill_random(&mut enc.iv);
            enc.data = hex2bin(data.as_bytes(), dlen)?;
        }
        Cmd::New(None) | Cmd::Update => {
            kernel_hal::rand::fill_random(&mut enc.iv);
            kernel_hal::rand::fill_random(&mut enc.data);
        }
    }
    Ok(enc)
}

/// `key_type_encrypted`.
pub struct Encrypted;
pub static ENCRYPTED: Encrypted = Encrypted;

fn prepared(enc: Enc) -> Prepared {
    Prepared {
        quotalen: enc.quotalen(),
        payload: Payload::Other(Arc::new(enc)),
        description: None,
        expiry: None,
    }
}

fn text(data: &[u8]) -> LxResult<&str> {
    if data.is_empty() || data.len() > 32767 {
        return Err(LxError::EINVAL);
    }
    core::str::from_utf8(data).map_err(|_| LxError::EINVAL)
}

impl KeyType for Encrypted {
    fn name(&self) -> &'static str {
        "encrypted"
    }
    fn preparse(&self, data: &[u8], caller: &Caller) -> LxResult<Prepared> {
        Ok(prepared(instantiate(text(data)?, caller)?))
    }
    fn can_update(&self) -> bool {
        true
    }
    /// `encrypted_update`: a new master for the same secret.
    fn update(&self, old: &Payload, data: &[u8], _caller: &Caller) -> LxResult<Prepared> {
        let Payload::Other(o) = old else {
            return Err(LxError::ENOKEY);
        };
        let old = o.downcast_ref::<Enc>().ok_or(LxError::EINVAL)?;
        let (_, _, master, _) = parse(text(data)?, false)?;
        valid_master(master, Some(&old.master))?;
        Ok(prepared(Enc {
            format: old.format.clone(),
            master: String::from(master),
            datalen: old.datalen.clone(),
            iv: old.iv,
            data: old.data.clone(),
        }))
    }
    fn can_read(&self) -> bool {
        true
    }
    /// `encrypted_read`: only the length when it does not fit.
    fn read(&self, payload: &Payload, buflen: usize, caller: &Caller) -> LxResult<Vec<u8>> {
        let Payload::Other(o) = payload else {
            return Err(LxError::EKEYREVOKED);
        };
        let enc = o.downcast_ref::<Enc>().ok_or(LxError::EINVAL)?;
        let enclen = round_up(enc.data.len());
        let head = alloc::format!("{} {} {} ", enc.format, enc.master, enc.datalen);
        let total = head.len() + (IV + 1 + enclen + HASH) * 2;
        if buflen < total {
            return Ok(alloc::vec![0; total]);
        }
        let mkey = master_key(enc, caller)?;
        let mut data = enc.data.clone();
        data.resize(enclen, 0);
        cbc(&derived("ENC_KEY", &mkey), &enc.iv, &mut data, true);
        let blob = datablob(enc, &data);
        let mac = hmac(&derived("AUTH_KEY", &mkey), &blob);
        let mut out = head.into_bytes();
        let hex = b"0123456789abcdef";
        let tail = blob[blob.len() - (IV + 1 + enclen)..]
            .iter()
            .chain(mac.iter());
        for b in tail {
            out.push(hex[(b >> 4) as usize]);
            out.push(hex[(b & 15) as usize]);
        }
        Ok(out)
    }
    fn describe(&self, payload: &Payload) -> String {
        match payload {
            Payload::Other(o) => match o.downcast_ref::<Enc>() {
                Some(e) => alloc::format!(": {}", e.quotalen()),
                None => String::new(),
            },
            _ => String::new(),
        }
    }
}
