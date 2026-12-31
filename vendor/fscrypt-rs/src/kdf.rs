//! The keys and IVs of an encrypted inode, derived from its master key the
//! way Linux does (`fs/crypto/keysetup.c`, `keysetup_v1.c`):
//!
//! - v1 policies: the master key encrypted with AES-128-ECB keyed by the
//!   inode's nonce; with `DIRECT_KEY`, the master key itself;
//! - v2 policies: HKDF-SHA512 of the master key, info `"fscrypt\0"`, a
//!   context byte and what that context names (the nonce for a per-file
//!   key; the mode, and the filesystem's UUID for `IV_INO_LBLK_*`).

use aes::Aes128;
use cipher::generic_array::GenericArray;
use cipher::{BlockEncrypt, KeyInit};
use sha2::Sha512;
use zeroize::Zeroize;

use crate::modes::{key_size, Cipher};
use crate::policy::{Context, Policy};
use crate::*;

/// HKDF contexts (`HKDF_CONTEXT_*`).
pub const CTX_KEY_IDENTIFIER: u8 = 1;
pub const CTX_PER_FILE_ENC_KEY: u8 = 2;
pub const CTX_DIRECT_KEY: u8 = 3;
pub const CTX_IV_INO_LBLK_64_KEY: u8 = 4;
pub const CTX_DIRHASH_KEY: u8 = 5;
pub const CTX_IV_INO_LBLK_32_KEY: u8 = 6;
pub const CTX_INODE_HASH_KEY: u8 = 7;

/// `HKDF-Expand(HKDF-Extract(no salt, master), "fscrypt\0" || context ||
/// info)` into `out`.
pub fn hkdf(master: &[u8], context: u8, info: &[u8], out: &mut [u8]) {
    let mut full = [0u8; 9 + 1 + 16 + 16];
    full[..8].copy_from_slice(b"fscrypt\0");
    full[8] = context;
    full[9..9 + info.len()].copy_from_slice(info);
    hkdf::Hkdf::<Sha512>::new(None, master)
        .expand(&full[..9 + info.len()], out)
        .expect("HKDF output length");
}

/// The identifier a v2 policy names a master key by.
pub fn key_identifier(master: &[u8]) -> [u8; KEY_IDENTIFIER_SIZE] {
    let mut id = [0u8; KEY_IDENTIFIER_SIZE];
    hkdf(master, CTX_KEY_IDENTIFIER, &[], &mut id);
    id
}

/// Which of the policy's modes an inode uses: regular files encrypt
/// their contents; directories their names, symlinks their target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyRole {
    Contents,
    Names,
}

#[derive(Clone, Copy, Debug)]
enum IvKind {
    /// The data unit's index (and zero for names).
    Plain,
    /// The index, then the nonce.
    Direct,
    /// 32-bit index, then the 32-bit inode number.
    InoLblk64,
    /// 32-bit (hash of the inode number + index).
    InoLblk32,
}

/// The key of one inode, ready to encrypt its data units or names.
pub struct InodeKey {
    cipher: Cipher,
    kind: IvKind,
    nonce: [u8; NONCE_SIZE],
    ino: u32,
    hashed_ino: u32,
    /// log2 of the data unit size.
    pub du_bits: u8,
}

impl InodeKey {
    /// The key of inode `ino` with context `ctx` on a filesystem with
    /// UUID `fs_uuid` and `block_bits`, from the raw `master` key. None if
    /// the master key is too short for the mode or the mode is not here.
    pub fn new(
        master: &[u8],
        ctx: &Context,
        role: KeyRole,
        ino: u64,
        fs_uuid: &[u8; 16],
        block_bits: u8,
    ) -> Option<Self> {
        let p = &ctx.policy;
        let mode = match role {
            KeyRole::Contents => p.contents_mode(),
            KeyRole::Names => p.filenames_mode(),
        };
        let size = key_size(mode);
        if size == 0 || master.len() < size {
            return None;
        }
        let flags = p.flags();
        let mut key = [0u8; MAX_KEY_SIZE];
        let k = &mut key[..size];
        let mut hashed_ino = 0;
        let kind = match p {
            Policy::V1 { .. } if flags & FLAG_DIRECT_KEY != 0 => {
                k.copy_from_slice(&master[..size]);
                IvKind::Direct
            }
            Policy::V1 { .. } => {
                let aes = Aes128::new(GenericArray::from_slice(&ctx.nonce));
                for (o, i) in k.chunks_exact_mut(16).zip(master.chunks_exact(16)) {
                    aes.encrypt_block_b2b(
                        GenericArray::from_slice(i),
                        GenericArray::from_mut_slice(o),
                    );
                }
                IvKind::Plain
            }
            Policy::V2 { .. } => {
                let mut info = [0u8; 17];
                info[0] = mode;
                info[1..].copy_from_slice(fs_uuid);
                if flags & FLAG_DIRECT_KEY != 0 {
                    hkdf(master, CTX_DIRECT_KEY, &info[..1], k);
                    IvKind::Direct
                } else if flags & FLAG_IV_INO_LBLK_64 != 0 {
                    hkdf(master, CTX_IV_INO_LBLK_64_KEY, &info, k);
                    IvKind::InoLblk64
                } else if flags & FLAG_IV_INO_LBLK_32 != 0 {
                    hkdf(master, CTX_IV_INO_LBLK_32_KEY, &info, k);
                    let mut hk = [0u8; 16];
                    hkdf(master, CTX_INODE_HASH_KEY, &[], &mut hk);
                    hashed_ino = hash_ino(&hk, ino);
                    hk.zeroize();
                    IvKind::InoLblk32
                } else {
                    hkdf(master, CTX_PER_FILE_ENC_KEY, &ctx.nonce, k);
                    IvKind::Plain
                }
            }
        };
        let cipher = Cipher::new(mode, k);
        key.zeroize();
        Some(InodeKey {
            cipher: cipher?,
            kind,
            nonce: ctx.nonce,
            ino: ino as u32,
            hashed_ino,
            du_bits: p.data_unit_bits(block_bits),
        })
    }

    /// The IV of data unit `index` (0 for names).
    pub fn iv(&self, index: u64) -> [u8; 32] {
        let mut iv = [0u8; 32];
        match self.kind {
            IvKind::Plain => iv[..8].copy_from_slice(&index.to_le_bytes()),
            IvKind::Direct => {
                iv[..8].copy_from_slice(&index.to_le_bytes());
                iv[8..24].copy_from_slice(&self.nonce);
            }
            IvKind::InoLblk64 => {
                iv[..4].copy_from_slice(&(index as u32).to_le_bytes());
                iv[4..8].copy_from_slice(&self.ino.to_le_bytes());
            }
            IvKind::InoLblk32 => {
                iv[..4].copy_from_slice(&self.hashed_ino.wrapping_add(index as u32).to_le_bytes())
            }
        }
        iv
    }

    pub fn cipher(&self) -> &Cipher {
        &self.cipher
    }

    /// Encrypt the data units in `buf` (whole units), the first being
    /// unit `first` of the file.
    pub fn encrypt_units(&self, first: u64, buf: &mut [u8]) -> bool {
        let n = 1usize << self.du_bits;
        buf.len() % n == 0
            && buf
                .chunks_exact_mut(n)
                .enumerate()
                .all(|(i, u)| self.cipher.encrypt(&self.iv(first + i as u64), u))
    }

    pub fn decrypt_units(&self, first: u64, buf: &mut [u8]) -> bool {
        let n = 1usize << self.du_bits;
        buf.len() % n == 0
            && buf
                .chunks_exact_mut(n)
                .enumerate()
                .all(|(i, u)| self.cipher.decrypt(&self.iv(first + i as u64), u))
    }
}

/// SipHash-2-4 of the inode number, keyed by the inode hash key, cut to
/// 32 bits (`IV_INO_LBLK_32`).
pub fn hash_ino(key: &[u8; 16], ino: u64) -> u32 {
    use core::hash::Hasher;
    let k0 = u64::from_le_bytes(key[..8].try_into().unwrap());
    let k1 = u64::from_le_bytes(key[8..].try_into().unwrap());
    let mut h = siphasher::sip::SipHasher24::new_with_keys(k0, k1);
    h.write(&ino.to_le_bytes());
    h.finish() as u32
}
