//! Built-in signatures (`fs/verity/signature.c`, `crypto/asymmetric_keys`):
//! an X.509 certificate loaded as an `asymmetric` key, and a detached
//! PKCS#7 `SignedData` over the file's formatted digest checked against
//! the certificates of the `.fs-verity` keyring.
//!
//! The errors are Linux's: a message that does not parse is `EBADMSG`
//! ([`SigError::BadMessage`]), a signer no certificate names is `ENOKEY`
//! ([`SigError::NoKey`]), a signature that does not verify is
//! `EKEYREJECTED` ([`SigError::Rejected`]), and an algorithm the kernel has
//! no code for is `ENOPKG` ([`SigError::NotSupported`]).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use cms::content_info::ContentInfo;
use cms::signed_data::{SignedData, SignerIdentifier};
use der::asn1::ObjectIdentifier;
use der::{Decode, Encode};
use rsa::pkcs1v15::Pkcs1v15Sign;
use rsa::traits::PublicKeyParts;
use rsa::PublicKey;
use sha2_oid::{Digest, Sha256, Sha512};
use x509_cert::Certificate;

/// Why a certificate or a signature was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigError {
    /// `EBADMSG`.
    BadMessage,
    /// `ENOKEY`.
    NoKey,
    /// `EKEYREJECTED`.
    Rejected,
    /// `ENOPKG`.
    NotSupported,
}

const ID_DATA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.7.1");
const ID_SIGNED_DATA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.7.2");
const ID_MESSAGE_DIGEST: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.4");
const ID_CONTENT_TYPE: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.3");
const RSA_ENCRYPTION: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.1");
const SHA256_WITH_RSA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.11");
const SHA512_WITH_RSA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.13");
const ID_SHA256: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.1");
const ID_SHA512: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.3");
const ID_CE_SKID: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.29.14");
const ID_AT_CN: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.4.3");
const ID_AT_O: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.4.10");
const ID_EMAIL: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.1");

/// A PKCS#1 `RSAPublicKey` of any size Linux's `rsa_check_key_length`
/// takes: from 512 bits up (the `rsa` crate's own floor is 1024, and
/// LTP's certificates are 512).
fn rsa_public_key(der_bytes: &[u8]) -> Result<PublicKey, SigError> {
    use rsa::BoxedUint;
    let k = rsa::pkcs1::RsaPublicKeyRef::from_der(der_bytes).map_err(|_| SigError::BadMessage)?;
    let uint = |b: &[u8]| {
        BoxedUint::from_be_slice(b, (b.len() * 8) as u32).map_err(|_| SigError::BadMessage)
    };
    let n = uint(k.modulus.as_bytes())?;
    let e = uint(k.public_exponent.as_bytes())?;
    PublicKey::new_with_size_limits(n, e, 512..=PublicKey::MAX_SIZE)
        .map_err(|_| SigError::BadMessage)
}

/// A certificate's public key, as the `asymmetric` key type keeps it.
#[derive(Debug, Clone)]
pub struct Cert {
    /// The key's description when the caller gave none
    /// (`x509_key_preparse`): the subject's CN, O or email, `": "`, and the
    /// subject key id (or else the serial) in hex.
    pub description: String,
    /// The issuer's `Name`, DER.
    issuer: Vec<u8>,
    /// The serial number's bytes.
    serial: Vec<u8>,
    /// The subject key identifier.
    skid: Option<Vec<u8>>,
    key: PublicKey,
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

impl Cert {
    /// Parse a DER X.509 certificate with an RSA key.
    pub fn from_der(der: &[u8]) -> Result<Cert, SigError> {
        // `asn1_ber_decoder` stops at the end of the certificate: bytes
        // after it (a C string's NUL, as LTP's keyctl05 passes) are left.
        let mut reader = der::SliceReader::new(der).map_err(|_| SigError::BadMessage)?;
        let cert = Certificate::decode(&mut reader).map_err(|_| SigError::BadMessage)?;
        let tbs = cert.tbs_certificate();
        let spki = tbs.subject_public_key_info();
        if spki.algorithm.oid != RSA_ENCRYPTION {
            return Err(SigError::NotSupported);
        }
        let key_der = spki
            .subject_public_key
            .as_bytes()
            .ok_or(SigError::BadMessage)?;
        let key = rsa_public_key(key_der)?;
        let skid = tbs.extensions().and_then(|exts| {
            exts.iter().find(|e| e.extn_id == ID_CE_SKID).and_then(|e| {
                der::asn1::OctetString::from_der(e.extn_value.as_bytes())
                    .ok()
                    .map(|o| o.as_bytes().to_vec())
            })
        });
        let serial = tbs.serial_number().as_bytes().to_vec();
        let mut name = None;
        for want in [ID_AT_CN, ID_AT_O, ID_EMAIL] {
            for atv in tbs.subject().iter() {
                if name.is_none() && atv.oid == want {
                    name = text_of(&atv.value);
                }
            }
        }
        let id = skid.as_deref().unwrap_or(&serial);
        let description = match name {
            Some(n) => format!("{}: {}", n, hex(id)),
            None => hex(id),
        };
        Ok(Cert {
            description,
            issuer: tbs.issuer().to_der().map_err(|_| SigError::BadMessage)?,
            serial,
            skid,
            key,
        })
    }

    /// The key's size in bits.
    pub fn bits(&self) -> usize {
        self.key.size() * 8
    }

    fn names(&self, sid: &SignerIdentifier) -> bool {
        match sid {
            SignerIdentifier::IssuerAndSerialNumber(isn) => {
                isn.serial_number.as_bytes() == &self.serial[..]
                    && isn.issuer.to_der().ok().as_deref() == Some(&self.issuer[..])
            }
            SignerIdentifier::SubjectKeyIdentifier(id) => {
                self.skid.as_deref() == Some(id.0.as_bytes())
            }
        }
    }
}

fn text_of(v: &der::Any) -> Option<String> {
    core::str::from_utf8(v.value()).ok().map(String::from)
}

enum Hash {
    Sha256,
    Sha512,
}

impl Hash {
    fn of(oid: &ObjectIdentifier) -> Result<Hash, SigError> {
        match *oid {
            ID_SHA256 => Ok(Hash::Sha256),
            ID_SHA512 => Ok(Hash::Sha512),
            _ => Err(SigError::NotSupported),
        }
    }
    fn digest(&self, data: &[u8]) -> Vec<u8> {
        match self {
            Hash::Sha256 => Sha256::digest(data).to_vec(),
            Hash::Sha512 => Sha512::digest(data).to_vec(),
        }
    }
    fn padding(&self) -> Pkcs1v15Sign {
        match self {
            Hash::Sha256 => Pkcs1v15Sign::new::<Sha256>(),
            Hash::Sha512 => Pkcs1v15Sign::new::<Sha512>(),
        }
    }
}

/// `verify_pkcs7_signature(data, pkcs7, keyring)`: every signer of the
/// detached `SignedData` `pkcs7` is named by one of `trusted` and signed
/// `data` with it.
pub fn verify_pkcs7<'a>(
    data: &[u8],
    pkcs7: &[u8],
    trusted: impl IntoIterator<Item = &'a Cert> + Clone,
) -> Result<(), SigError> {
    let ci = ContentInfo::from_der(pkcs7).map_err(|_| SigError::BadMessage)?;
    if ci.content_type != ID_SIGNED_DATA {
        return Err(SigError::BadMessage);
    }
    let sd: SignedData = ci.content.decode_as().map_err(|_| SigError::BadMessage)?;
    if sd.encap_content_info.econtent_type != ID_DATA {
        return Err(SigError::BadMessage);
    }
    if sd.encap_content_info.econtent.is_some() {
        // Not detached: Linux compares the content it was given with it;
        // fsverity-utils never embeds it.
        return Err(SigError::BadMessage);
    }
    if sd.signer_infos.0.is_empty() {
        return Err(SigError::BadMessage);
    }
    for si in sd.signer_infos.0.iter() {
        let hash = Hash::of(&si.digest_alg.oid)?;
        match si.signature_algorithm.oid {
            RSA_ENCRYPTION => {}
            SHA256_WITH_RSA if matches!(hash, Hash::Sha256) => {}
            SHA512_WITH_RSA if matches!(hash, Hash::Sha512) => {}
            SHA256_WITH_RSA | SHA512_WITH_RSA => return Err(SigError::BadMessage),
            _ => return Err(SigError::NotSupported),
        }
        let digest = hash.digest(data);
        let signed = match &si.signed_attrs {
            None => digest,
            Some(attrs) => {
                // `pkcs7_digest`: the attributes carry the content's digest
                // and type, and the signature is over them, as a SET.
                let mut saw_type = false;
                let mut md = None;
                for a in attrs.iter() {
                    if a.oid == ID_MESSAGE_DIGEST {
                        md = a.values.iter().next().map(|v| v.value().to_vec());
                    } else if a.oid == ID_CONTENT_TYPE {
                        saw_type = true;
                    }
                }
                if !saw_type {
                    return Err(SigError::BadMessage);
                }
                match md {
                    Some(m) if m == digest => {}
                    Some(_) => return Err(SigError::Rejected),
                    None => return Err(SigError::BadMessage),
                }
                hash.digest(&attrs.to_der().map_err(|_| SigError::BadMessage)?)
            }
        };
        let cert = trusted
            .clone()
            .into_iter()
            .find(|c| c.names(&si.sid))
            .ok_or(SigError::NoKey)?;
        cert.key
            .verify(hash.padding(), &signed, si.signature.as_bytes())
            .map_err(|_| SigError::Rejected)?;
    }
    Ok(())
}
