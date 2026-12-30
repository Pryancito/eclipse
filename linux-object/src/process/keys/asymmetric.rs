//! The `asymmetric` key type (`crypto/asymmetric_keys`): an X.509
//! certificate's RSA public key (`x509_key_parser`) or a PKCS#8 RSA private
//! key (`pkcs8_key_parser`), the `.fs-verity` keyring fs-verity's built-in
//! signatures are checked against, `KEYCTL_PKEY_QUERY`, and the
//! restrictions `KEYCTL_RESTRICT_KEYRING` takes with this type.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use fsverity::sig::{Cert, SigError};

use super::{
    find_key, restriction_check, system_keyring, Caller, Key, KeyType, Payload, Prepared,
    Restriction, KEY_POS_SEARCH, KEY_USR_READ, KEY_USR_SEARCH, KEY_USR_VIEW, KEY_USR_WRITE,
};
use crate::error::{LxError, LxResult};

/// What an `asymmetric` key holds.
pub enum Asym {
    /// A certificate's public key.
    Public(Arc<Cert>),
    /// A private key, of `bits` bits.
    Private { bits: usize },
}

impl Asym {
    fn bits(&self) -> usize {
        match self {
            Asym::Public(c) => c.bits(),
            Asym::Private { bits } => *bits,
        }
    }
}

/// `key_type_asymmetric`.
pub struct Asymmetric;
pub static ASYMMETRIC: Asymmetric = Asymmetric;

/// `KEYCTL_PKEY_QUERY`'s operations bits.
pub const SUPPORTS_ENCRYPT: u32 = 0x01;
pub const SUPPORTS_DECRYPT: u32 = 0x02;
pub const SUPPORTS_SIGN: u32 = 0x04;
pub const SUPPORTS_VERIFY: u32 = 0x08;

fn asym_of(payload: &Payload) -> Option<&Asym> {
    match payload {
        Payload::Other(o) => o.downcast_ref::<Asym>(),
        _ => None,
    }
}

/// A PKCS#8 RSA private key's size in bits, if `der` is one.
fn pkcs8_bits(der: &[u8]) -> Option<usize> {
    use rsa::pkcs8::DecodePrivateKey;
    use rsa::traits::PublicKeyParts;
    rsa::PrivateKey::from_pkcs8_der(der)
        .ok()
        .map(|k| k.size() * 8)
}

impl KeyType for Asymmetric {
    fn name(&self) -> &'static str {
        "asymmetric"
    }

    /// `asymmetric_key_preparse`: each parser in turn; `EBADMSG` when none
    /// knows the data, `ENOPKG` for a certificate with a key other than RSA.
    fn preparse(&self, data: &[u8], _caller: &Caller) -> LxResult<Prepared> {
        let (asym, description) = match Cert::from_der(data) {
            Ok(cert) => {
                let d = cert.description.clone();
                (Asym::Public(Arc::new(cert)), Some(d))
            }
            Err(SigError::NotSupported) => return Err(LxError::ENOPKG),
            Err(_) => match pkcs8_bits(data) {
                Some(bits) => (Asym::Private { bits }, None),
                None => return Err(LxError::EBADMSG),
            },
        };
        Ok(Prepared {
            payload: Payload::Other(Arc::new(asym)),
            // `x509_key_preparse` and `pkcs8_key_preparse`: `quotalen = 100`.
            quotalen: 100,
            description,
            expiry: None,
        })
    }

    /// `asymmetric_key_describe`: the subtype, its algorithm and the ids.
    fn describe(&self, payload: &Payload) -> String {
        match asym_of(payload) {
            Some(a @ Asym::Public(_)) => alloc::format!(": X509.rsa{} []", a.bits()),
            Some(a @ Asym::Private { .. }) => alloc::format!(": PKCS8.rsa{} []", a.bits()),
            None => String::new(),
        }
    }

    /// `asymmetric_lookup_restriction`: `builtin_trusted`,
    /// `builtin_and_secondary_trusted` and `key_or_keyring:<serial>[:chain]`;
    /// anything else is `EINVAL`.
    fn lookup_restriction(&self, restriction: Option<&str>) -> LxResult<Restriction> {
        let r = restriction.ok_or(LxError::EINVAL)?;
        if r == "builtin_trusted" || r == "builtin_and_secondary_trusted" {
            // No certificate was built into this kernel: none is trusted.
            return Ok(restriction_check("asymmetric", None, signed_by_none));
        }
        let Some(rest) = r.strip_prefix("key_or_keyring:") else {
            return Err(LxError::EINVAL);
        };
        let (serial, chain) = match rest.split_once(':') {
            Some((s, "chain")) => (s, true),
            Some(_) => return Err(LxError::EINVAL),
            None => (rest, false),
        };
        let serial: i32 = serial.parse().map_err(|_| LxError::EINVAL)?;
        let trusted = if serial == 0 {
            None
        } else {
            Some(find_key(serial).ok_or(LxError::ENOKEY)?)
        };
        if trusted.is_none() && !chain {
            return Err(LxError::EINVAL);
        }
        let keyring = trusted.as_ref().filter(|k| k.is_keyring()).cloned();
        Ok(restriction_check("asymmetric", keyring, signed_by_none))
    }
}

/// `restrict_link_by_signature` with no key to check a signature against:
/// `EOPNOTSUPP` for a key of another type, `ENOKEY` for an `asymmetric` one.
fn signed_by_none(key: &Key) -> LxResult<()> {
    if key.type_name() != "asymmetric" {
        return Err(LxError::EOPNOTSUPP);
    }
    Err(LxError::ENOKEY)
}

/// `KEYCTL_PKEY_QUERY`'s answer (`struct keyctl_pkey_query`).
pub struct PkeyQuery {
    pub supported_ops: u32,
    pub key_size: u32,
    pub max_data_size: u16,
    pub max_sig_size: u16,
    pub max_enc_size: u16,
    pub max_dec_size: u16,
}

/// `software_key_query`: what an RSA key can do and on how many bytes.
pub fn pkey_query(key: &Key) -> LxResult<PkeyQuery> {
    if key.type_name() != "asymmetric" {
        return Err(LxError::EOPNOTSUPP);
    }
    key.validate()?;
    key.with_payload(|p| {
        let a = asym_of(p).ok_or(LxError::EOPNOTSUPP)?;
        let bytes = (a.bits() / 8) as u16;
        let ops = match a {
            Asym::Public(_) => SUPPORTS_ENCRYPT | SUPPORTS_VERIFY,
            Asym::Private { .. } => {
                SUPPORTS_ENCRYPT | SUPPORTS_VERIFY | SUPPORTS_DECRYPT | SUPPORTS_SIGN
            }
        };
        Ok(PkeyQuery {
            supported_ops: ops,
            key_size: a.bits() as u32,
            max_data_size: bytes,
            max_sig_size: bytes,
            max_enc_size: bytes,
            max_dec_size: bytes,
        })
    })
}

/// The kernel's `.fs-verity` keyring (`fsverity_init_signature`): root's,
/// searched by its possessor; viewed, read, written, searched and set by
/// root.
pub fn fs_verity_keyring() -> Arc<Key> {
    const KEY_USR_SETATTR: u32 = 0x0020_0000;
    system_keyring(
        ".fs-verity",
        KEY_POS_SEARCH
            | KEY_USR_VIEW
            | KEY_USR_READ
            | KEY_USR_WRITE
            | KEY_USR_SEARCH
            | KEY_USR_SETATTR,
    )
}

impl Key {
    /// The certificates of the `asymmetric` keys linked into this keyring
    /// that are still usable.
    pub fn certificates(&self) -> Vec<Arc<Cert>> {
        self.keys()
            .unwrap_or_default()
            .iter()
            .filter(|k| k.type_name() == "asymmetric" && k.validate().is_ok())
            .filter_map(|k| {
                k.with_payload(|p| match asym_of(p) {
                    Some(Asym::Public(c)) => Some(c.clone()),
                    _ => None,
                })
            })
            .collect()
    }
}
