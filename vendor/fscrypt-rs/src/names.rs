//! Encrypted filenames (`fs/crypto/fname.c`): names padded with NULs and
//! encrypted with the directory's key, the names shown in their place when
//! the key is absent ("no-key names"), and the on-disk form of an
//! encrypted symlink's target.

use alloc::vec::Vec;

use sha2::{Digest, Sha256};

use crate::kdf::InodeKey;
use crate::modes::MIN_LEN;

/// The bytes of a ciphertext name a no-key name keeps whole; past them it
/// keeps a SHA-256 of the rest (`struct fscrypt_nokey_name`).
const NOKEY_BYTES: usize = 149;
const NOKEY_HEAD: usize = 8;
pub const NOKEY_MAX: usize = NOKEY_HEAD + NOKEY_BYTES + 32;
/// The longest no-key name, encoded (252, within `NAME_MAX`).
pub const NOKEY_MAX_ENCODED: usize = (NOKEY_MAX * 4).div_ceil(3);

/// The length of a name of `len` bytes once encrypted, or None if it is
/// longer than `max`.
pub fn encrypted_len(len: usize, padding: usize, max: usize) -> Option<usize> {
    if len > max {
        return None;
    }
    Some(len.max(MIN_LEN).next_multiple_of(padding).min(max))
}

/// `name` encrypted (the IV is the inode's for unit 0).
pub fn encrypt(key: &InodeKey, name: &[u8], padding: usize, max: usize) -> Option<Vec<u8>> {
    let mut v = Vec::from(name);
    v.resize(encrypted_len(name.len(), padding, max)?, 0);
    key.cipher().encrypt(&key.iv(0), &mut v).then_some(v)
}

/// The name an encrypted one stands for, without its padding. None if it
/// is too short to be a ciphertext (`EUCLEAN`).
pub fn decrypt(key: &InodeKey, ct: &[u8]) -> Option<Vec<u8>> {
    if ct.len() < MIN_LEN {
        return None;
    }
    let mut v = Vec::from(ct);
    if !key.cipher().decrypt(&key.iv(0), &mut v) {
        return None;
    }
    let end = v.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    v.truncate(end);
    Some(v)
}

/// The name shown for ciphertext `ct` when the key is absent; `hash` and
/// `minor` are the directory's hash of the entry (0 where it keeps none).
pub fn nokey_name(ct: &[u8], hash: u32, minor: u32) -> Vec<u8> {
    let mut raw = Vec::with_capacity(NOKEY_MAX);
    raw.extend_from_slice(&hash.to_le_bytes());
    raw.extend_from_slice(&minor.to_le_bytes());
    if ct.len() <= NOKEY_BYTES {
        raw.extend_from_slice(ct);
    } else {
        raw.extend_from_slice(&ct[..NOKEY_BYTES]);
        raw.extend_from_slice(&Sha256::digest(&ct[NOKEY_BYTES..]));
    }
    base64url_encode(&raw)
}

/// A no-key name a lookup was given, decoded.
pub struct NoKey {
    pub hash: u32,
    pub minor: u32,
    bytes: Vec<u8>,
    sha: Option<[u8; 32]>,
}

impl NoKey {
    /// None if `name` is no no-key name (the lookup then finds nothing).
    pub fn parse(name: &[u8]) -> Option<Self> {
        if name.len() > NOKEY_MAX_ENCODED {
            return None;
        }
        let raw = base64url_decode(name)?;
        let n = raw.len();
        if n <= NOKEY_HEAD || (n > NOKEY_HEAD + NOKEY_BYTES && n != NOKEY_MAX) {
            return None;
        }
        let hash = u32::from_le_bytes(raw[..4].try_into().unwrap());
        let minor = u32::from_le_bytes(raw[4..8].try_into().unwrap());
        let (bytes, sha) = if n == NOKEY_MAX {
            (
                raw[NOKEY_HEAD..NOKEY_HEAD + NOKEY_BYTES].to_vec(),
                Some(raw[NOKEY_HEAD + NOKEY_BYTES..].try_into().unwrap()),
            )
        } else {
            (raw[NOKEY_HEAD..].to_vec(), None)
        };
        Some(NoKey {
            hash,
            minor,
            bytes,
            sha,
        })
    }

    /// Whether the entry whose ciphertext name is `ct` is the one named.
    pub fn matches(&self, ct: &[u8]) -> bool {
        match &self.sha {
            None => ct == &self.bytes[..],
            Some(sha) => {
                ct.len() > NOKEY_BYTES
                    && ct[..NOKEY_BYTES] == self.bytes[..]
                    && Sha256::digest(&ct[NOKEY_BYTES..])[..] == sha[..]
            }
        }
    }
}

/// An encrypted symlink's target as the inode keeps it
/// (`struct fscrypt_symlink_data`: a 16-bit length, then the ciphertext).
pub fn symlink_to_disk(ct: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(2 + ct.len());
    v.extend_from_slice(&(ct.len() as u16).to_le_bytes());
    v.extend_from_slice(ct);
    v
}

/// The ciphertext of an encrypted symlink's target, None if `disk` is
/// malformed (`EUCLEAN`).
pub fn symlink_from_disk(disk: &[u8]) -> Option<&[u8]> {
    let n = u16::from_le_bytes(disk.get(..2)?.try_into().unwrap()) as usize;
    if n == 0 || 2 + n > disk.len() {
        return None;
    }
    Some(&disk[2..2 + n])
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// RFC 4648 base64url, without padding.
pub fn base64url_encode(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity((src.len() * 4).div_ceil(3));
    let (mut acc, mut bits) = (0u32, 0u32);
    for &b in src {
        acc = (acc << 8) | b as u32;
        bits += 8;
        while bits >= 6 {
            bits -= 6;
            out.push(B64[((acc >> bits) & 63) as usize]);
        }
    }
    if bits > 0 {
        out.push(B64[((acc << (6 - bits)) & 63) as usize]);
    }
    out
}

/// The inverse of [`base64url_encode`]; None for a character outside the
/// alphabet or leftover bits that are not zero.
pub fn base64url_decode(src: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(src.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for &c in src {
        let v = B64.iter().position(|&x| x == c)? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    if bits >= 6 || acc & ((1 << bits) - 1) != 0 {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_round_trip() {
        for n in 0..40 {
            let v: Vec<u8> = (0..n as u8).map(|x| x.wrapping_mul(37)).collect();
            let e = base64url_encode(&v);
            assert_eq!(e.len(), (n * 4usize).div_ceil(3));
            assert_eq!(base64url_decode(&e).unwrap(), v);
        }
        assert!(base64url_decode(b"A").is_none());
        assert!(base64url_decode(b"AB").is_none(), "leftover bits set");
        assert!(base64url_decode(b"a+").is_none());
    }

    #[test]
    fn padding() {
        assert_eq!(encrypted_len(1, 4, 255), Some(16));
        assert_eq!(encrypted_len(17, 4, 255), Some(20));
        assert_eq!(encrypted_len(17, 32, 255), Some(32));
        assert_eq!(encrypted_len(250, 32, 255), Some(255));
        assert_eq!(encrypted_len(256, 4, 255), None);
        assert_eq!(NOKEY_MAX_ENCODED, 252);
    }

    #[test]
    fn nokey_names_match_their_ciphertext() {
        let short = [7u8; 40];
        let n = nokey_name(&short, 0, 0);
        let k = NoKey::parse(&n).unwrap();
        assert!(k.matches(&short) && !k.matches(&short[..39]));
        let long = [9u8; 255];
        let n = nokey_name(&long, 1, 2);
        assert_eq!(n.len(), NOKEY_MAX_ENCODED);
        let k = NoKey::parse(&n).unwrap();
        assert_eq!((k.hash, k.minor), (1, 2));
        let mut other = long;
        other[254] = 0;
        assert!(k.matches(&long) && !k.matches(&other));
    }
}
